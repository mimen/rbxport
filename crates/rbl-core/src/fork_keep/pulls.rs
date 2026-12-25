//! Every state a pull can leave a stick in, and what recovery makes of each.
//!
//! A real publication runs on a [`Stick`], which lists the states. Each is
//! laid out, recovered as the exporter does it, and synced again. The states
//! a pull during that recovery can leave are treated the same way in turn.
//!
//! `PULLS=2` also pulls the stick during that recovery, and `PULLS=3` during
//! the one after it as well. Those take long: see `SECONDS` and `SAVE`.
//! `PLAN` picks a plan by name, `PART=k/n` runs a part of its states, `LOOK`
//! prints those whose trail has that text, `PULLS_REPORT` names the report.
//!
//! `SECONDS` ends a run early, and `SAVE` names a file to go on from next time.
//!
//! macOS repairs a stick that was pulled when it is plugged in again, so each
//! state is also tried as it is after that ([`mounted`]). macOS 15 was seen
//! leaving one as it was, and a player never repairs.
//!
//! What no writer on FAT can avoid is in [`known`], with the reason. It is
//! counted in the report, and allowed at no other moment than its own.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::stick::{on, set_time, weight, State, Stick, Thing, FREED, LATE, OLD, STAGED};
use crate::durable::{is_device_changed, Publication};

/// This version knows no such error.
fn back_without(_: &std::io::Error) -> Option<()> { None }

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
    /// The stick has room for a second copy of the libraries, and of nothing else.
    full: bool,
    /// An edit of the stick itself: no record, and nothing to verify.
    edit: bool,
}

fn files(list: &[(&str, &str)]) -> Files {
    list.iter().map(|(path, text)| (PathBuf::from(path), text.as_bytes().to_vec())).collect()
}

fn plans() -> [Plan; 4] {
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
    // Other libraries and cues for the songs that were there.
    let mut edited = old.clone();
    edited.retain(|path, _| !path.to_string_lossy().contains("db-"));
    edited.extend(new.iter().filter(|(path, _)| old.contains_key(*path) && !path.starts_with("Contents") && **path != Path::new(RECORD)).map(|(path, bytes)| (path.clone(), bytes.clone())));
    [
        Plan { name: "a sync", old: old.clone(), new: new.clone(), moves: moves.clone(), full: false, edit: false },
        Plan { name: "a sync without room", old: old.clone(), new: new.clone(), moves, full: true, edit: false },
        Plan { name: "a first sync", old: Files::new(), new, moves: Vec::new(), full: false, edit: false },
        Plan { name: "an edit", old, new: edited, moves: Vec::new(), full: false, edit: true },
    ]
}

fn order(paths: &mut [PathBuf]) {
    // This version publishes in the order of the paths: `files.sort()` in the exporter.
    paths.sort();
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
fn sync(root: &Path, plan: &Plan, moves: &[(&str, &str)], whole: bool) -> std::io::Result<()> {
    let new = &plan.new;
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
    // A renamed song has one name at a time.
    paths.extend(there.into_keys().filter(|path| !new.contains_key(path) && !(moves.iter().any(|(from, _)| Path::new(from) == path))));
    order(&mut paths);
    if plan.edit { return publication.commit(&paths); }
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
fn recover(root: &Path, plan: &Plan, refuse: bool, asked: &mut bool) -> std::io::Result<()> {
    match Publication::recover(root, JOURNAL) {
        Err(error) if is_device_changed(&error) => {
            // The exporter names it by the time, so a scrap under one name is no reason to stop. One above them all is.
            let free = |keep: &PathBuf| keep.symlink_metadata().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            let keep = (1..100).map(|n| root.join(format!("PIONEER/rbxport/recovered-{n}"))).find(free).ok_or_else(|| std::io::Error::other("no folder can be made in PIONEER/rbxport"))?;
            Publication::set_aside(root, JOURNAL, &keep).map(|_| ())
        }
        other => other,
    }?;
    if Publication::validation_pending(root, JOURNAL) {
        *asked = true;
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

/// The files recovery named as lost, when the stick has the old set but for those:
/// each is gone, or is the new set's. One that reads as anything else is never let pass.
fn named(said: &[String], left: &State, plan: &Plan) -> Option<String> {
    let said = said.iter().find_map(|said| said.strip_prefix("The previous library is back, without ")?.strip_suffix(". Sync again to write what is missing"))?;
    let mut whole = left.clone();
    for path in said.split(", ").map(PathBuf::from) {
        let there = bytes_at(left, &path);
        if there.is_some() && there.as_ref() != plan.new.get(&path) || whole.contains_key(&path) && there.is_none() { return None; }
        whole.insert(path.clone(), Thing::File { bytes: Arc::new(plan.old.get(&path)?.clone()), time: OLD });
    }
    (which(&whole, plan) == Ok("old")).then(|| said.to_owned())
}

/// What following one state gave.
#[derive(Default)]
struct Found {
    wrong: Vec<String>,
    /// What recovery said was lost, and was.
    named: Option<String>,
    /// A sync that was rightly refused: see [`refused_for_room`].
    limit: Option<&'static str>,
    /// How many syncs it takes until one goes through.
    tries: usize,
    /// The errors on the way. A sync goes on after some of them.
    said: Vec<String>,
    /// Whether the new set was to be verified, so that a refusal makes a difference.
    asked: bool,
    next: Vec<(State, String)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Pull {
    #[serde(with = "super::stick::saved")]
    state: State,
    trail: String,
}

/// Recovers the stick `pull` left and syncs it again, unless one just like it was in `synced`.
fn follow(pull: &Pull, plan: &Plan, refuse: bool, watch: bool, synced: &Mutex<HashSet<u64>>) -> Found {
    let mut found = Found::default();
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &pull.state);
    (stick.room, stick.watch, stick.intent) = (room(plan, &pull.state), watch, LATE + 1000);
    let mut stopped = 0;
    let (mut said, mut stick) = on(stick, || {
        let mut said = Vec::new();
        for _ in 0..4 {
            match recover(&root, plan, refuse, &mut found.asked) {
                Ok(()) => return (true, said),
                Err(error) => {
                    // The sync goes on after this one: `before_sync` in the exporter.
                    if back_without(&error).is_none() { stopped += 1; }
                    said.push(error.to_string());
                }
            }
        }
        (false, said)
    });
    found.next = std::mem::take(&mut stick.states);
    found.tries = stopped + 1;
    found.said = said.1.clone();
    if said.0 && stopped > 0 && !refuse { found.wrong.push(format!("one more sync is not enough: {}", said.1.join(" THEN "))); }
    stick.watch = false;
    if !said.0 {
        said.1.dedup();
        found.wrong.push(format!("refuses for good: {}", said.1.join(" THEN ")));
        return found;
    }
    let left = stick.state();
    if let Err(mixed) = which(&left, plan) {
        match named(&said.1, &left, plan) {
            Some(lost) => found.named = Some(lost),
            None => found.wrong.push(format!("{}: {mixed}", if said.1.is_empty() { "mixed, and said nothing" } else { "mixed, and said so" })),
        }
    }
    // Whoever wrote the libraries last, their songs are there. `which` leaves out a library that is another program's.
    if let (Err(why), None) = (plays(plan, |path| bytes_at(&left, path)), &found.named) { found.wrong.push(format!("after recovery, {why}")); }
    // SQLite replays the log it finds beside a database, whoever wrote either.
    if bytes_at(&left, Path::new(LIBRARIES[0])).is_some_and(|bytes| bytes.starts_with(b"their ")) {
        for log in ["-wal", "-shm"].map(|end| PathBuf::from(format!("{}{end}", LIBRARIES[0]))) {
            if bytes_at(&left, &log).is_some_and(|bytes| bytes_at(&pull.state, &log) != Some(bytes)) { found.wrong.push(format!("{} is back beside another program's database", log.display())); }
        }
    }
    if left.keys().any(|path| path == Path::new(JOURNAL)) { found.wrong.push("the journal is still there".into()); }
    found.wrong.append(&mut stick.harm);
    if !synced.lock().unwrap().insert(mark(&left)) { return found; }
    let (mut done, mut stick) = on(stick, || sync(&root, plan, &[], false));
    if let Some(reason) = done.as_ref().err().and_then(|error| refused_for_room(plan, error)) {
        // A way out: nothing was lost, and freeing some space is enough.
        if which(&stick.state(), plan).ok() != which(&left, plan).ok() { found.wrong.push("a sync refused for room changed the stick".into()); }
        found.limit = Some(reason);
        stick.room = Some(1000);
        (done, stick) = on(stick, || sync(&root, plan, &[], false));
    }
    found.wrong.extend(stick.harm.iter().map(|harm| format!("in the next sync, {harm}")));
    match done {
        Err(error) => found.wrong.push(format!("the next sync fails: {error}")),
        Ok(()) => {
            let last = stick.state();
            if which(&last, plan) != Ok("new") && which(&last, plan) != Ok("old") || bytes_at(&last, Path::new(LIBRARIES[1])) != Some(b"new pdb".to_vec()) {
                found.wrong.push(format!("the next sync leaves {:?}", which(&last, plan)));
            }
            for path in last.keys().filter(|path| path.components().count() == 1 && ours(path)) {
                let name = path.to_string_lossy();
                if !name.starts_with(".rbxport-damaged-") && !name.starts_with(".rbxport-write") && !last.iter().any(|(at, thing)| at.starts_with(path) && matches!(thing, Thing::Scrap(_))) {
                    found.wrong.push(format!("the next sync leaves {name}"));
                }
            }
        }
    }
    found
}

/// Why no writer can do better, for what a player may meet on a stick as it was pulled. Recovery heals both.
fn known(plan: &Plan, why: &str, trail: &str) -> Option<&'static str> {
    let replaced = trail.split_once(" rename to ").and_then(|(_, rest)| rest.split_once(" [")).map(|(path, _)| path);
    if replaced.is_some_and(|path| why == format!("{path} is missing") || why.ends_with(&format!("lists cues that are gone: {path}"))) {
        // Apple's drivers take the old entry out, then write the new one: `renameItem` in msdos_appex/FATVolume.m, and
        // `msdosfs_vnop_rename`. Both changes are mostly in one block and so arrive together; FAT has no way to ask for it.
        return Some("a rename on FAT that replaces a file is two changes to the folder");
    }
    if plan.full && replaced.and_then(|path| path.strip_prefix(".rbxport-publication/.previous/")).is_some_and(|path| path.starts_with("PIONEER/USBANLZ") && why.ends_with(&format!("lists cues that are gone: {path}"))) {
        // Refusing the sync for this could refuse the one that makes room. The libraries are copied before it starts.
        return Some("cues move aside when the stick has no room for a copy of them, as upstream has it for every file");
    }
    if plan.full && why.contains(" (old ") && why.contains("lists Contents/A/before.mp3, which is None") {
        // `fork_order::old_names` keeps the old name until the end whenever both copies fit.
        return Some("a renamed song has one name at a time when the stick has no room for a second copy");
    }
    None
}

/// Why a sync may be refused on a stick without room: the plan leaves just enough for its own libraries.
fn refused_for_room(plan: &Plan, error: &std::io::Error) -> Option<&'static str> {
    (plan.full && error.kind() == std::io::ErrorKind::StorageFull).then_some("another program made a library bigger on a full stick, and no copy of it fits: the sync says so, and goes through once there is room")
}

/// The stick before the sync.
fn before(plan: &Plan) -> State {
    let mut state = State::new();
    for (path, bytes) in &plan.old {
        for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) { state.insert(folder.to_owned(), Thing::Folder); }
        state.insert(path.clone(), Thing::File { bytes: Arc::new(bytes.clone()), time: OLD });
    }
    state.insert("PIONEER".into(), Thing::Folder);
    state
}

/// The states after a pull during the sync itself, and those where another program wrote to the stick since.
fn pulled(plan: &Plan) -> Vec<Pull> {
    let state = before(plan);
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &state);
    (stick.room, stick.watch, stick.watch_from) = (room(plan, &state), true, None);
    let (synced, stick) = on(stick, || sync(&root, plan, &plan.moves, true));
    synced.unwrap();
    assert_eq!(which(&stick.state(), plan), Ok("new"));
    assert_eq!(stick.harm, Vec::<String>::new());
    let mut pulls = Vec::new();
    for (state, at) in stick.states {
        let mut both = Some(state.clone());
        for library in LIBRARIES.map(PathBuf::from) {
            let (Some(Thing::File { bytes, .. }), false) = (state.get(&library), state.values().any(|thing| *thing == Thing::SameFile(library.clone()))) else { both = None; continue };
            let theirs = Thing::File { bytes: Arc::new([b"their ", &bytes[..]].concat()), time: LATE };
            if let Some(both) = &mut both { both.insert(library.clone(), theirs.clone()); }
            let mut state = state.clone();
            state.insert(library.clone(), theirs);
            pulls.push(Pull { state, trail: format!("{at}, then {} rewritten", library.display()) });
        }
        // rekordbox writes both as soon as it sees the stick.
        if let Some(state) = both { pulls.push(Pull { state, trail: format!("{at}, then both libraries rewritten") }); }
        // The FAT32 driver of macOS 15 gives files a later time for some seconds after a sync.
        let mut later = state.clone();
        for (path, thing) in &mut later {
            if let (false, Thing::File { time, .. }) = (ours(path), thing) { if *time == STAGED { *time = LATE; } }
        }
        if later != state { pulls.push(Pull { state: later, trail: format!("{at}, times moved") }); }
        pulls.extend(mounted(&state).into_iter().map(|(state, how)| Pull { state, trail: format!("{at}{how}") }));
        pulls.push(Pull { state, trail: at });
    }
    pulls
}

/// How far a plan has come, so that a long run can be made in parts.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Tally {
    states: usize,
    /// States met so far, by hash.
    seen: HashSet<u64>,
    /// Sticks that were synced after they recovered.
    synced: HashSet<u64>,
    left: std::collections::VecDeque<Pull>,
    wrong: BTreeMap<String, Vec<String>>,
    limits: BTreeMap<String, usize>,
    /// What recovery said was lost, and was.
    named: BTreeMap<String, usize>,
    /// What recovery said on the way, and how often.
    #[serde(default)]
    said: BTreeMap<String, usize>,
    /// How often it took so many syncs. More than one only for a set that is made not to verify.
    tries: BTreeMap<usize, usize>,
}

impl Tally {
    fn start(plan: &Plan) -> Self {
        let mut all = pulled(plan);
        if let Some((k, n)) = std::env::var("PART").ok().and_then(|part| part.split_once('/').map(|(k, n)| (k.parse::<usize>().unwrap(), n.parse::<usize>().unwrap()))) {
            all = all.into_iter().enumerate().filter(|(at, _)| at % n == k).map(|(_, pull)| pull).collect();
        }
        if let Ok(look) = std::env::var("LOOK") {
            all.retain(|pull| pull.trail.contains(&look));
            for pull in &all {
                eprintln!("== {}", pull.trail);
                for (path, thing) in &pull.state { eprintln!("   {} {}", path.display(), match thing { Thing::File { bytes, time } => format!("{:?} {time}", String::from_utf8_lossy(&bytes[..bytes.len().min(40)])), other => format!("{other:?}") }); }
            }
        }
        let mut tally = Self { states: all.len(), seen: all.iter().map(|pull| mark(&pull.state)).collect(), ..Self::default() };
        // A player meets the stick as it was pulled.
        for pull in all.iter().filter(|pull| !pull.trail.contains("repaired")) {
            let Err(why) = plays(plan, |path| bytes_at(&pull.state, path)) else { continue };
            match known(plan, &why, &pull.trail) {
                Some(reason) => *tally.limits.entry(format!("{why}, for {reason}")).or_default() += 1,
                None => tally.wrong.entry(format!("as pulled: {why}")).or_default().push(pull.trail.clone()),
            }
        }
        tally.left = all.into();
        tally
    }

    fn report(&self, plan: &Plan) -> String {
        let mut report = format!("{}: {} states of the sync, {} in all, {} left, {} faults\n", plan.name, self.states, self.seen.len(), self.left.len(), self.wrong.len());
        report += &format!("  so many syncs until one went through: {:?}\n", self.tries);
        for (said, count) in &self.said { report += &format!("  said, {count} times: {said}\n"); }
        for (lost, count) in &self.named { report += &format!("  named as lost, {count} times: {lost}\n"); }
        for (why, count) in &self.limits { report += &format!("  known limit, {count} states: {why}\n"); }
        for (why, trails) in &self.wrong {
            let mut trails = trails.clone();
            trails.sort_by_key(String::len);
            report += &format!("  {} x {why}\n      {}\n", trails.len(), trails.iter().take(3).cloned().collect::<Vec<_>>().join("\n      "));
        }
        report
    }
}

/// Drops the folders of scraps put aside: nothing looks at them again, and there may be ever more of them.
fn forget_scraps(state: &mut State) {
    let aside = |path: &Path| path.iter().next().is_some_and(|name| name.to_string_lossy().starts_with(".rbxport-damaged-"));
    if !state.values().any(|thing| matches!(thing, Thing::SameFile(real) | Thing::SameFolder(real) if aside(real))) { state.retain(|path, _| !aside(path)); }
}

/// What is free on a stick without room, by what a publication already keeps on it.
fn room(plan: &Plan, state: &State) -> Option<usize> {
    let kept = |path: &Path| path.iter().any(|part| part == ".previous" || [".spare-", ".outgoing-"].iter().any(|start| part.to_string_lossy().starts_with(start)));
    let taken: usize = state.iter().map(|(path, thing)| if let (true, Thing::File { bytes, .. }) = (kept(path) && !path.ends_with("manifest.json"), thing) { weight(bytes) } else { 0 }).sum();
    let libraries: usize = LIBRARIES.iter().filter_map(|library| plan.old.get(Path::new(library))).map(|bytes| weight(bytes)).sum();
    plan.full.then(|| libraries.saturating_sub(taken))
}

#[test]
fn a_stick_without_room_for_its_libraries_is_refused_as_it_was() {
    let plan = plans().into_iter().find(|plan| plan.full).unwrap();
    let (folder, state) = (tempfile::tempdir().unwrap(), before(&plan));
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &state);
    (stick.room, stick.watch) = (room(&plan, &state).map(|room| room - 1), false);
    let (synced, stick) = on(stick, || sync(&root, &plan, &plan.moves, true));
    let error = synced.unwrap_err();
    assert!(error.kind() == std::io::ErrorKind::StorageFull && error.to_string().contains("Its songs and libraries are as they were"), "{error}");
    let mut after = stick.state();
    after.retain(|path, _| !path.starts_with(".rbxport-write.lock"));
    assert_eq!(after, state);
}

fn mark(state: &State) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::hash::DefaultHasher::new();
    state.hash(&mut hasher);
    hasher.finish()
}

/// The other ways a pulled stick can look once it is plugged into a Mac.
///
/// Repairing FAT32, the second name `fsck_msdos` meets for one place is cut to no bytes, or removed when it is a folder,
/// and so is one whose place is free (`remove_or_truncate` in lib_fsck_msdos/dir.c). `fsck_exfat` does the same, as tried
/// on images with macOS 26. Which name is second depends on the order of the folders, so both ways are tried. Without a
/// repair, FAT32 answers EINVAL for a name whose place is free.
fn mounted(state: &State) -> Vec<(State, &'static str)> {
    let freed = |thing: &Thing| matches!(thing, Thing::File { bytes, .. } if bytes[..] == *FREED);
    let odd = |thing: &Thing| freed(thing) || matches!(thing, Thing::SameFile(_) | Thing::SameFolder(_) | Thing::Scrap(_));
    if !state.values().any(odd) { return Vec::new(); }
    let mut ways = vec![(repaired(state, true), ", repaired"), (repaired(state, false), ", repaired the other way")];
    if state.values().any(freed) {
        let gone: Vec<_> = state.iter().filter(|(_, thing)| freed(thing)).map(|(path, _)| path.clone()).collect();
        let bare = state.iter().map(|(path, thing)| (path.clone(), if freed(thing) || matches!(thing, Thing::SameFile(real) if gone.contains(real)) { Thing::Scrap(false) } else { thing.clone() })).collect();
        ways.push((bare, ", not repaired"));
    }
    ways
}

fn repaired(state: &State, first: bool) -> State {
    // The other way round, a doubled folder keeps its second name, with all that is in it.
    let mut kept = state.clone();
    for (path, thing) in state {
        let Thing::SameFolder(real) = thing else { continue };
        kept.remove(path);
        if first { continue; }
        let to = |at: &Path| at.strip_prefix(real).map_or_else(|_| at.to_owned(), |rest| if rest.as_os_str().is_empty() { path.clone() } else { path.join(rest) });
        kept = kept.into_iter().map(|(at, thing)| (to(&at), if let Thing::SameFile(real) = &thing { Thing::SameFile(to(real)) } else { thing })).collect();
    }
    let mut done = State::new();
    for (path, thing) in &kept {
        let empty = |time| Thing::File { bytes: Arc::default(), time };
        // Every name of this file, in the order of the state, and the bytes under the one that has them there.
        let names: Vec<&PathBuf> = { let real = if let Thing::SameFile(real) = thing { real } else { path }; kept.iter().filter(|(at, thing)| *at == real || **thing == Thing::SameFile(real.clone())).map(|(at, _)| at).collect() };
        let bytes = names.iter().find_map(|at| if let Some(Thing::File { bytes, time }) = kept.get(*at) { Some((bytes.clone(), *time)) } else { None });
        done.insert(path.clone(), match (thing, bytes) {
            (Thing::Scrap(true), _) => continue,
            (Thing::File { .. } | Thing::SameFile(_), Some((bytes, time))) => {
                let winner = if first { names[0] } else { names[names.len() - 1] };
                if bytes[..] == *FREED || path != winner { empty(time) } else { Thing::File { bytes, time } }
            }
            (Thing::Folder, _) => Thing::Folder,
            _ => empty(LATE),
        });
    }
    // What was in a folder that went is gone too.
    let whole = |path: &Path| path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()).all(|folder| done.contains_key(folder));
    done.iter().filter(|(path, _)| whole(path)).map(|(path, thing)| (path.clone(), thing.clone())).collect()
}

#[test]
fn a_repaired_stick_has_one_whole_name_for_a_doubled_file() {
    let file = |text: &str| Thing::File { bytes: Arc::new(text.as_bytes().to_vec()), time: OLD };
    let state: State = [("a", Thing::Folder), ("a/x", file("song")), ("b", Thing::Folder), ("b/x", Thing::SameFile("a/x".into())), ("c", Thing::SameFolder("a".into())), ("d", Thing::Scrap(true)), ("e", Thing::Scrap(false))]
        .into_iter().map(|(path, thing)| (PathBuf::from(path), thing)).collect();
    let list = |state: &State| state.iter().filter(|(_, thing)| **thing != Thing::Folder).map(|(path, thing)| format!("{} {}", path.display(), if let Thing::File { bytes, .. } = thing { bytes.len() } else { 99 })).collect::<Vec<_>>();
    assert_eq!(list(&repaired(&state, true)), ["a/x 4", "b/x 0", "e 0"]);
    assert_eq!(list(&repaired(&state, false)), ["b/x 0", "c/x 4", "e 0"]);
}

/// The record's folder is new on a stick whose first sync was pulled. Settling another program's
/// changes needs it before the record does, and a half-made one could never hold a record.
#[test]
fn settling_never_leaves_a_half_made_folder_where_the_record_goes() {
    let plan = plans().into_iter().find(|plan| plan.name == "a first sync").unwrap();
    let folder = Path::new("PIONEER/rbxport");
    let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
    for pull in pulled(&plan).iter().filter(|pull| pull.trail.ends_with("rewritten") && !pull.state.contains_key(folder)) {
        tried += 1;
        for (state, at) in follow(pull, &plan, false, true, &synced).next {
            assert!(!matches!(state.get(folder), Some(Thing::Scrap(_))), "{} > {at}", pull.trail);
        }
    }
    assert!(tried > 0, "no pull left libraries without a record's folder");
}

#[test]
fn every_pull_leaves_a_stick_that_recovers_and_syncs_again() {
    let env = |name: &str| std::env::var(name).ok();
    let deepest: usize = env("PULLS").map_or(1, |pulls| pulls.parse().unwrap());
    let limit = env("SECONDS").map_or(std::time::Duration::MAX, |n| std::time::Duration::from_secs(n.parse().unwrap()));
    let clock = std::time::Instant::now();
    let (mut report, mut failed) = (String::new(), false);
    for plan in plans() {
        if env("PLAN").is_some_and(|only| plan.name != only) { continue; }
        let save = env("SAVE").map(|save| PathBuf::from(format!("{save}-{}.json", plan.name.replace(' ', "-"))));
        let saved = save.as_ref().and_then(|save| std::fs::read(save).ok()).map(|bytes| serde_json::from_slice(&bytes).unwrap());
        // Each thread takes a state, and is counted in `.1` while it is at it.
        let mut tally: Tally = saved.unwrap_or_else(|| Tally::start(&plan));
        let synced = Mutex::new(std::mem::take(&mut tally.synced));
        let work = Mutex::new((tally, 0));
        std::thread::scope(|scope| {
            for _ in 0..env("RUST_TEST_THREADS").and_then(|n| n.parse().ok()).unwrap_or(4) {
                scope.spawn(|| while clock.elapsed() < limit {
                    let pull = { let mut work = work.lock().unwrap(); let pull = work.0.left.pop_front(); if pull.is_some() { work.1 += 1; } else if work.1 == 0 { return; } pull };
                    let Some(pull) = pull else { std::thread::sleep(std::time::Duration::from_millis(1)); continue };
                    let all = pull.trail.matches(" > ").count() + 1 < deepest;
                    let mut found = vec![(pull.trail.clone(), follow(&pull, &plan, false, all, &synced))];
                    if found[0].1.asked { found.push((format!("{} (refused)", pull.trail), follow(&pull, &plan, true, all, &synced))); }
                    let mut work = work.lock().unwrap();
                    for (trail, found) in found {
                        for why in found.wrong { work.0.wrong.entry(why).or_default().push(trail.clone()); }
                        if let Some(lost) = found.named { *work.0.named.entry(lost).or_default() += 1; }
                        *work.0.tries.entry(found.tries).or_default() += 1;
                        for said in found.said { *work.0.said.entry(format!("{}{said}", if trail.ends_with("(refused)") { "when the new set is made not to verify: " } else { "" })).or_default() += 1; }
                        if let Some(reason) = found.limit { *work.0.limits.entry(format!("the next sync is refused, for {reason}")).or_default() += 1; }
                        for (mut state, at) in found.next {
                            forget_scraps(&mut state);
                            for (state, how) in mounted(&state).into_iter().chain([(state, "")]) {
                                if work.0.seen.insert(mark(&state)) { work.0.left.push_back(Pull { state, trail: format!("{trail} > {at}{how}") }); }
                            }
                        }
                    }
                    work.1 -= 1;
                });
            }
        });
        let mut tally = work.into_inner().unwrap().0;
        tally.synced = synced.into_inner().unwrap();
        failed |= !tally.wrong.is_empty();
        report += &tally.report(&plan);
        if let Some(save) = save { std::fs::write(save, serde_json::to_vec(&tally).unwrap()).unwrap(); }
    }
    std::fs::write(env("PULLS_REPORT").unwrap_or("/dev/stderr".into()), &report).unwrap();
    assert!(!failed, "{report}");
}

/// What this version makes of the sticks `burn/w-speed-back-new` wrote.
#[test]
fn a_stick_pulled_by_a_newer_version_is_recovered_or_refused() {
    let plan = &plans()[0];
    let pulls: Vec<Pull> = serde_json::from_slice(&std::fs::read("/tmp/rbx-way-back.json").unwrap()).unwrap();
    let mut told: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for pull in &pulls {
        let new = LIBRARIES.iter().filter(|library| bytes_at(&pull.state, Path::new(library)).is_some_and(|bytes| bytes.starts_with(b"new"))).count();
        let journal = pull.state.contains_key(Path::new(JOURNAL));
        let plays = plays(plan, |path| bytes_at(&pull.state, path)).is_ok();
        let found = follow(pull, plan, false, false, &Mutex::new(HashSet::new()));
        let end = if found.wrong.is_empty() { "RECOVERS and syncs".to_owned() } else { found.wrong.join(" AND ") };
        let kind = format!("journal {journal}, libraries switched {new} of 2, plays before recovery {plays}: {end}");
        told.entry(kind).or_insert_with(|| (0, pull.trail.clone())).0 += 1;
    }
    eprintln!("WAYBACK read {} sticks", pulls.len());
    for (kind, (count, trail)) in told { eprintln!("WAYBACK {count:4} x {kind} | first at {trail}"); }
}

/// The sticks this version refuses for good, as it leaves them, for the newer version to recover: `burn/w-speed-back-new2`.
#[test]
fn what_is_left_of_a_refused_stick_is_written_for_the_newer_version() {
    let plan = &plans()[0];
    let pulls: Vec<Pull> = serde_json::from_slice(&std::fs::read("/tmp/rbx-way-back.json").unwrap()).unwrap();
    let mut refused = Vec::new();
    for pull in &pulls {
        let new = LIBRARIES.iter().filter(|library| bytes_at(&pull.state, Path::new(library)).is_some_and(|bytes| bytes.starts_with(b"new"))).count();
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let mut stick = Stick::lay_out(&root, &pull.state);
        (stick.room, stick.watch, stick.intent) = (room(plan, &pull.state), false, LATE + 1000);
        let (said, stick) = on(stick, || {
            let mut said = Vec::new();
            for _ in 0..4 {
                match recover(&root, plan, false, &mut false) {
                    Ok(()) => return None,
                    Err(error) => said.push(error.to_string()),
                }
            }
            said.dedup();
            Some(said)
        });
        let Some(said) = said else { continue };
        let state = stick.state();
        let mark = if state.contains_key(&Path::new(JOURNAL).join(".incomplete")) { "with .incomplete" } else { "without .incomplete" };
        let same = if state == pull.state { "stick unchanged" } else { "stick changed" };
        refused.push(Pull { state, trail: format!("{mark}, {same}, {new} of 2 switched | {} | {}", said.join(" THEN "), pull.trail) });
    }
    std::fs::write("/tmp/rbx-way-back-refused.json", serde_json::to_vec(&refused).unwrap()).unwrap();
    eprintln!("WAYBACK read {} sticks, refused {} for good, {} of them with .incomplete", pulls.len(), refused.len(), refused.iter().filter(|pull| pull.trail.starts_with("with .")).count());
}

fn way_back(plan: &Plan, what: &str) -> String { format!("/tmp/rbx-way-back-{what}-{}.json", plan.name.replace(' ', "-")) }

/// Every stick a pull left, as this version leaves it: refused, recovered, and synced after that. For `burn/w-speed-back-new4`.
#[test]
fn what_is_left_of_every_stick_is_written_for_the_newer_version() {
    for plan in plans() {
        let pulls: Vec<Pull> = serde_json::from_slice(&std::fs::read(way_back(&plan, "pulled")).unwrap()).unwrap();
        let mut left = Vec::new();
        let mut told: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for pull in &pulls {
            let new = LIBRARIES.iter().filter(|library| bytes_at(&pull.state, Path::new(library)).is_some_and(|bytes| bytes.starts_with(b"new"))).count();
            let at = if pull.state.contains_key(Path::new(JOURNAL)) { format!("in the switch, {new} of 2 switched") } else { "outside the switch".to_owned() };
            let folder = tempfile::tempdir().unwrap();
            let root = folder.path().canonicalize().unwrap();
            let mut stick = Stick::lay_out(&root, &pull.state);
            (stick.room, stick.watch, stick.intent) = (room(&plan, &pull.state), false, LATE + 1000);
            let ((through, mut said), stick) = on(stick, || {
                let mut said = Vec::new();
                for _ in 0..4 {
                    match recover(&root, &plan, false, &mut false) {
                        Ok(()) => return (true, said),
                        Err(error) => said.push(error.to_string()),
                    }
                }
                (false, said)
            });
            said.dedup();
            let said = said.join(" THEN ");
            let state = stick.state();
            let mut keep = |state: State, group: String| {
                told.entry(group.clone()).or_insert_with(|| (0, pull.trail.clone())).0 += 1;
                left.push(Pull { state, trail: format!("{group} | {said} | {}", pull.trail) });
            };
            if !through {
                let mark = if state.contains_key(&Path::new(JOURNAL).join(".incomplete")) { "with .incomplete" } else { "without .incomplete" };
                keep(state, format!("{at}, refused {mark}"));
                continue;
            }
            let set = |state: &State| which(state, &plan).map_or_else(|why| format!("MIXED, {why}"), |set| format!("the {set} set"));
            keep(state.clone(), format!("{at}, recovered: {}", set(&state)));
            let (done, stick) = on(stick, || sync(&root, &plan, &[], false));
            let state = stick.state();
            let end = match done { Ok(()) => set(&state), Err(error) if refused_for_room(&plan, &error).is_some() => "refused for room".to_owned(), Err(error) => format!("FAILS, {error}") };
            keep(state, format!("{at}, recovered and synced: {end}"));
        }
        std::fs::write(way_back(&plan, "left"), serde_json::to_vec(&left).unwrap()).unwrap();
        eprintln!("WAYBACK {} | read {} sticks, wrote {}", plan.name, pulls.len(), left.len());
        for (kind, (count, trail)) in told { eprintln!("WAYBACK {} | {count:4} x {kind} | first at {trail}", plan.name); }
    }
}

/// Try only: a newer version's journal has a list, `.at-home`. This one does with each stick what it does without it.
#[test]
fn try_the_list_of_a_newer_version_changes_nothing() {
    let mut differ = 0;
    for plan in plans() {
        let pulls: Vec<Pull> = serde_json::from_slice(&std::fs::read(format!("/tmp/w-exporter-list-{}.json", plan.name.replace(' ', "-"))).unwrap()).unwrap();
        let list = Path::new(JOURNAL).join(".at-home");
        let end = |state: State, trail: &str| {
            let folder = tempfile::tempdir().unwrap();
            let root = folder.path().canonicalize().unwrap();
            let mut stick = Stick::lay_out(&root, &state);
            (stick.room, stick.watch, stick.intent) = (room(&plan, &state), false, LATE + 1000);
            let (_, stick) = on(stick, || { for _ in 0..4 { if recover(&root, &plan, false, &mut false).is_ok() { break; } } });
            let mut left = stick.state();
            left.retain(|path, _| !path.ends_with(".at-home"));
            let found = follow(&Pull { state, trail: trail.to_owned() }, &plan, false, false, &Mutex::new(HashSet::new()));
            // This version gives a finished journal a name by chance.
            let plain = |text: String| text.split(".rbxport-retired-").enumerate().map(|(k, part)| if k == 0 { part.to_owned() } else { format!(".rbxport-retired-{}", part.get(6..).unwrap_or_default()) }).collect::<String>();
            (found.wrong.into_iter().map(plain).collect::<Vec<_>>(), found.tries, left)
        };
        let (mut told, mut tried) = (BTreeMap::<String, (usize, String)>::new(), 0);
        for pull in pulls.iter().filter(|pull| pull.state.contains_key(&list)) {
            tried += 1;
            let mut bare = pull.state.clone();
            bare.remove(&list);
            let (with, without) = (end(pull.state.clone(), &pull.trail), end(bare, &pull.trail));
            if with != without { differ += 1; }
            let end = format!("{}, {} syncs, {:?}", if with == without { "the same" } else { "DIFFERENT" }, with.1, with.0);
            told.entry(end).or_insert_with(|| (0, pull.trail.clone())).0 += 1;
        }
        eprintln!("LIST {}: {tried} sticks with the list", plan.name);
        for (end, (count, first)) in told { eprintln!("LIST {}: {count} x {end} | first at {first}", plan.name); }
        let mut own = pulled(&plan);
        own.retain(|pull| !pull.trail.contains(", then ") && !pull.trail.contains("times moved"));
        std::fs::write(format!("/tmp/w-exporter-old-{}.json", plan.name.replace(' ', "-")), serde_json::to_vec(&own).unwrap()).unwrap();
    }
    assert_eq!(differ, 0);
}

/// Try only: what another program writes in a file that has two names, and where it is after recovery.
#[test]
fn try_what_is_written_in_a_file_with_two_names() {
    for plan in plans() {
        let mut ends = BTreeMap::<String, usize>::new();
        for pull in pulled(&plan).iter().filter(|pull| !pull.trail.contains("times") && !pull.trail.contains(", then ")) {
            let pairs: Vec<(PathBuf, PathBuf)> = pull.state.iter().filter_map(|(path, thing)| if let Thing::SameFile(real) = thing { Some((path.clone(), real.clone())) } else { None })
                .filter_map(|(one, other)| if ours(&one) && !ours(&other) { Some((other, one)) } else if ours(&other) && !ours(&one) { Some((one, other)) } else { None }).collect();
            for (name, twin) in pairs {
                for (clock, time) in [("late", LATE), ("early", OLD)] {
                    let mut state = pull.state.clone();
                    let bytes = [b"their ".as_slice(), &bytes_at(&state, &name).unwrap()].concat();
                    for name in [&name, &twin] { if let Some(thing @ Thing::File { .. }) = state.get_mut(name) { *thing = Thing::File { bytes: Arc::new(bytes.clone()), time }; } }
                    let beside = |state: &State| bytes_at(state, Path::new(LIBRARIES[0])).map_or("none".into(), |bytes| String::from_utf8_lossy(&bytes).into_owned());
                    for (state, how) in mounted(&state).into_iter().chain([(state, "")]) {
                        let folder = tempfile::tempdir().unwrap();
                        let root = folder.path().canonicalize().unwrap();
                        let mut stick = Stick::lay_out(&root, &state);
                        stick.watch = false;
                        let (done, stick) = on(stick, || { let mut said = Vec::new(); for _ in 0..4 { match recover(&root, &plan, false, &mut false) { Ok(()) => { said.push("done".to_owned()); break; } Err(error) => said.push(error.to_string()) } } said.dedup(); said });
                        let left = stick.state();
                        let kept: Vec<String> = left.keys().filter(|path| bytes_at(&left, path).is_some_and(|have| have == bytes)).map(|path| path.display().to_string()).collect();
                        let place = twin.iter().next().unwrap().to_string_lossy().into_owned() + if twin.iter().nth(1).is_some_and(|part| part == ".previous") { "/.previous" } else { "" };
                        *ends.entry(format!("{} {}, also in {place}, {clock}{how}, library was {:?}: {done:?}, library now {:?}, theirs at {kept:?}, harm {:?}", if kept.is_empty() { "LOST" } else { "kept" }, name.display(), beside(&state), beside(&left), stick.harm)).or_default() += 1;
                    }
                }
            }
        }
        for (end, count) in ends { eprintln!("TWO {}: {count} x {end}", plan.name); }
    }
}
