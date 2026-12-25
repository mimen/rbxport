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
//! state is also tried as it is after that ([`mounted`]). A repair can fail,
//! and another system may mount the stick first.
//!
//! What no writer on FAT can avoid is in [`known`], with the reason. It is
//! counted in the report, and allowed at no other moment than its own.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::stick::{on, set_time, weight, State, Stick, Thing, LATE, OLD, STAGED};
use crate::durable::{is_device_changed, Publication};

fn back_without(_: &std::io::Error) -> Option<()> { None }

const JOURNAL: &str = ".rbxport-publication";
const RECORD: &str = "PIONEER/rbxport/manifest.json";
const LIBRARIES: [&str; 2] = ["PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/export.pdb"];
const LOGS: [&str; 2] = ["PIONEER/rekordbox/exportLibrary.db-wal", "PIONEER/rekordbox/exportLibrary.db-shm"];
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
        ("PIONEER/rekordbox/export.pdb", "old export pdb"),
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
        ("PIONEER/rekordbox/exportExt.pdb", "new export ext"),
        ("PIONEER/rekordbox/export.pdb", "new export pdb"),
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

/// The order `fork_order.rs` in the exporter gives.
fn order(paths: &mut [PathBuf], _: &Path, _: &Path, _: &BTreeSet<PathBuf>) {
    // The released version publishes in the order of the paths: `files.sort()` in its exporter.
    paths.sort();
}

fn walk(root: &Path, folder: &Path, found: &mut Files) {
    for entry in std::fs::read_dir(root.join(folder)).into_iter().flatten().flatten() {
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

/// The song that another program puts in `folder`. Its name says where that is.
fn guest(folder: &Path) -> PathBuf {
    folder.join(format!("guest {}.mp3", folder.display().to_string().replace('/', "+")))
}

/// The folder a name was given for, if [`guest`] gave it.
fn guest_of(path: &Path) -> Option<PathBuf> {
    Some(path.file_name()?.to_str()?.strip_prefix("guest ")?.strip_suffix(".mp3")?.replace('+', "/").into())
}

/// `state` after another program put a song in each folder of the library. On macOS 15 nothing repairs a pulled stick,
/// so a new folder can have its two names then. With `over`, it writes over the songs and cues rbxport has in such a
/// folder instead, and there is `None` when there are none. A library it writes is a case of its own: see [`pulled`].
fn with_guests(state: &State, over: bool) -> Option<State> {
    let (mut with, mut wrote) = (state.clone(), false);
    let mut put = |path: PathBuf, bytes: Vec<u8>| { with.insert(path, Thing::File { bytes: Arc::new(bytes), time: LATE }); wrote = true; };
    for (path, thing) in state.iter().filter(|(path, _)| !ours(path)) {
        match thing {
            Thing::Folder if !over => put(guest(path), b"guest".to_vec()),
            Thing::SameFolder(real) => for (at, thing) in state.iter().filter(|(at, _)| at.starts_with(real)) {
                match thing {
                    Thing::Folder if !over => put(at.join(guest(&path.join(at.strip_prefix(real).unwrap())).file_name().unwrap()), b"guest".to_vec()),
                    Thing::File { bytes, .. } if over && at.extension().is_some_and(|kind| kind == "mp3" || kind == "DAT") => put(at.clone(), [b"written over: ", &bytes[..]].concat()),
                    _ => {}
                }
            },
            _ => {}
        }
    }
    wrote.then_some(with)
}

/// The time a player gives what it writes, whose clock was never set.
const NO_CLOCK: u64 = 1_000_000_000;

/// What the exporter tells of a library or cue file, for the texts that stand for them here: whether it is the beginning
/// of one. Another program's is whole, also when it is short: see [`rewritten`].
#[allow(dead_code)]
fn is_cut(path: &Path, _: u64) -> bool {
    let whole = ["old library", "new library", "old export pdb", "new export pdb", "new export ext", "old cues", "new cues", "cues of new"];
    std::fs::read(path).is_ok_and(|bytes| bytes.len() > 3 && whole.iter().any(|text| text.len() > bytes.len() && text.as_bytes().starts_with(&bytes)))
}

/// The states a repair can leave that cuts one library or cue file down to half, where the journal has a whole one or a
/// rollback takes the file away.
fn cut(state: &State, plan: &Plan) -> Vec<(State, String)> {
    let has = |path: &Path| bytes_at(state, path);
    if has(&Path::new(JOURNAL).join("publication.json")).is_none() { return Vec::new(); }
    let files = plan.new.keys().filter(|path| path.starts_with("PIONEER/rekordbox") || path.starts_with("PIONEER/USBANLZ"));
    files.filter_map(|path| {
        let Some(Thing::File { bytes, time }) = state.get(path) else { return None };
        let waits = has(&Path::new(JOURNAL).join(path)).is_some();
        let (old, kept) = (plan.old.get(path), has(&Path::new(JOURNAL).join(".previous").join(path)));
        let whole = kept.as_ref() == old && if waits { old == Some(&**bytes) } else { plan.new.get(path) == Some(&**bytes) };
        if !whole || state.values().any(|thing| *thing == Thing::SameFile(path.clone())) { return None; }
        let mut with = state.clone();
        with.insert(path.clone(), Thing::File { bytes: Arc::new(bytes[..bytes.len() / 2].to_vec()), time: *time });
        Some((with, format!(", then {} cut to half", path.display())))
    }).collect()
}

/// `state` after another program wrote these libraries anew at `time`, and made them `short` or not. `None` where it did
/// so before, or one is not whole.
fn rewritten(state: &State, libraries: &[&str], time: u64, short: bool) -> Option<State> {
    let mut with = state.clone();
    for library in libraries.iter().map(PathBuf::from) {
        let Some(Thing::File { bytes, .. }) = state.get(&library) else { return None };
        if bytes.starts_with(b"their ") || state.values().any(|thing| *thing == Thing::SameFile(library.clone())) { return None; }
        with.insert(library, Thing::File { bytes: Arc::new([b"their ", &bytes[..if short { 3 } else { bytes.len() }]].concat()), time });
    }
    Some(with)
}

/// Whether `path` is in what recovery put aside for good.
fn aside(path: &Path) -> bool {
    path.iter().next().is_some_and(|name| name.to_string_lossy().starts_with(".rbxport-damaged-"))
}

/// Whether another program wrote what is at `path`: see [`with_guests`].
fn is_theirs(path: &Path, thing: &Thing) -> bool {
    guest_of(path).is_some() || matches!(thing, Thing::File { bytes, .. } if bytes.starts_with(b"written over: "))
}

/// Whether `path` is a folder that a first sync made before anything else ([`Publication::make_folders`]), and `real`
/// its name in the stage, which a pull left it as well. Nothing of ours is in it, and the next sync parts the two.
fn early(state: &State, plan: &Plan, path: &Path, real: &Path) -> bool {
    let staged = real.parent().is_some_and(|stage| stage.to_string_lossy().starts_with(".rbxport-staging-") && stage.components().count() == 1);
    plan.old.is_empty() && ["Contents", "PIONEER", "PIONEER/rekordbox"].iter().any(|made| path == Path::new(made))
        && staged && real.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".folder-"))
        && state.iter().all(|(at, thing)| !at.starts_with(real) || *thing == Thing::Folder || is_theirs(at, thing))
}

/// `state` with all under the library's name of a folder that has its second one aside, or in an old stage: [`early`].
fn shown(state: &State, plan: &Plan) -> State {
    let mut shown = state.clone();
    for (path, thing) in state.iter().filter(|(path, _)| !ours(path)) {
        let Thing::SameFolder(real) = thing else { continue };
        if !aside(real) && !early(state, plan, path, real) { continue; }
        for (at, thing) in state.iter().filter(|(at, _)| at.starts_with(real)) {
            shown.remove(at);
            shown.insert(if at == real { path.clone() } else { path.join(at.strip_prefix(real).unwrap()) }, thing.clone());
        }
    }
    shown
}

/// The names that stand for one place. Two that were put aside may, and a folder of the library may share its place
/// with a name that was, when another program has something in it or it did so in `was`. Without that the next sync is
/// still to come, which parts what is in an old stage.
fn one_place(state: &State, plan: &Plan, was: Option<&State>) -> Vec<String> {
    let real = |state: &State, path: &Path| match state.get(path) { Some(Thing::SameFolder(real) | Thing::SameFile(real)) => Some(real.clone()), _ => None };
    let theirs = |folder: &Path| state.iter().any(|(at, thing)| at.starts_with(folder) && is_theirs(at, thing));
    state.keys().filter_map(|path| Some((path, real(state, path)?))).filter(|(path, other)| {
        let known = !ours(path) && (theirs(other) || was.is_some_and(|was| real(was, path).is_some_and(|other| aside(&other))));
        !(aside(other) && (aside(path) || known)) && !(was.is_none() && (ours(path) && ours(other) || early(state, plan, path, other)))
    }).map(|(path, other)| format!("{} and {} are one", path.display(), other.display())).collect()
}

/// What another program put on the stick `before`, as [`with_guests`] has it, that is not there `after`. A repair in
/// between can have taken the library's name of the folder it is in. Then it only has to be somewhere.
fn guests_gone(before: &State, after: &State) -> Vec<String> {
    let over = |path: &Path| bytes_at(before, path).filter(|bytes| bytes.starts_with(b"written over: "));
    let gone = before.keys().filter_map(|path| {
        let at = guest_of(path).map(|folder| guest(&folder));
        let there = match &at {
            Some(at) if bytes_at(before, at).is_some() => bytes_at(after, at).is_some_and(|bytes| bytes == b"guest"),
            Some(at) => after.keys().any(|path| path.file_name() == at.file_name() && bytes_at(after, path).is_some_and(|bytes| bytes == b"guest")),
            None => over(path).is_none_or(|bytes| { let path = path.strip_prefix(JOURNAL).unwrap_or(path); bytes_at(after, path) == Some(bytes) }),
        };
        (!there).then(|| format!("another program's {} is gone", at.as_deref().unwrap_or(path).display()))
    });
    gone.collect::<BTreeSet<_>>().into_iter().collect()
}

/// Makes the stick hold `new`, as an export does: only what differs is touched.
fn sync(root: &Path, plan: &Plan, moves: &[(&str, &str)], whole: bool) -> std::io::Result<()> {
    let new = &plan.new;
    let publication = Publication::new(root, JOURNAL)?;
    let mut there = Files::new();
    walk(root, Path::new(""), &mut there);
    there.retain(|path, _| guest_of(path).is_none());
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
    paths.extend(there.into_keys().filter(|path| !new.contains_key(path) && !(moves.iter().any(|(from, _)| Path::new(from) == path))));
    order(&mut paths, root, publication.stage(), &moved);
    if plan.edit { return publication.commit(&paths); }
    publication.commit_retained_staged_checked(&paths, &BTreeSet::new(), || std::io::Result::Ok(()))?;
    publication.seal(Path::new(RECORD), &sealed(new))?;
    publication.finalize()?;
    // The exporter takes the folders away that this emptied.
    for path in paths.iter().filter(|path| !new.contains_key(*path)) {
        for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) { if std::fs::remove_dir(root.join(folder)).is_err() { break; } }
    }
    Ok(())
}

fn sealed(set: &Files) -> Vec<u8> {
    [set.get(Path::new(RECORD)).map_or(&b""[..], |bytes| &bytes[..]), b", sealed"].concat()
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
            if path.starts_with("Contents") && found.as_ref().map(|found| found.strip_prefix(b"written over: ").unwrap_or(found)) != Some(bytes) {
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
    let (state, mut there) = (&shown(state, plan), Files::new());
    for (path, thing) in state.iter().filter(|(path, thing)| !ours(path) && !matches!(thing, Thing::Folder)) {
        let Some(bytes) = bytes_at(state, path) else { return Err(format!("{thing:?} at {}", path.display())) };
        there.insert(path.clone(), bytes);
    }
    // Another writer's library stands for either, and its logs are that writer's too: see `follow`.
    let logs = LOGS.map(PathBuf::from);
    let mut theirs: Vec<&Path> = LIBRARIES.iter().map(Path::new).filter(|library| bytes_at(state, library).is_some_and(|bytes| bytes.starts_with(b"their "))).collect();
    if theirs.contains(&Path::new(LIBRARIES[0])) { theirs.extend(logs.iter().map(PathBuf::as_path)); }
    // So does a song of ours that it wrote over, which stays as it is: see `guests_gone`.
    let over: Vec<PathBuf> = there.iter().filter(|(_, bytes)| bytes.starts_with(b"written over: ")).map(|(path, _)| path.clone()).collect();
    theirs.extend(over.iter().map(PathBuf::as_path));
    there.retain(|path, _| !theirs.contains(&path.as_path()) && guest_of(path).is_none());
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
    // Another program's library may list the songs of either set, so all of both may be there. The rest is of one set.
    let songs = |path: &&PathBuf| !path.starts_with("PIONEER/rekordbox") && *path != Path::new(RECORD);
    let both = plan.old.iter().chain(&plan.new).filter(|(path, _)| songs(path) && !over.contains(path)).all(|(path, _)| there.get(path).is_some_and(|have| [plan.old.get(path), plan.new.get(path)].contains(&Some(have))))
        && there.keys().filter(songs).all(|path| plan.old.contains_key(path) || plan.new.contains_key(path));
    if both && theirs.len() > over.len() {
        let rest = |set: &Files| set.keys().chain(there.keys()).filter(|path| !songs(path) && !theirs.contains(&path.as_path())).all(|path| there.get(path) == set.get(path) || path == Path::new(RECORD) && there.get(path) == Some(&sealed(set)));
        if rest(&plan.old) { return Ok("old, with the new songs"); }
        if !plan.old.is_empty() && rest(&plan.new) { return Ok("new, with the old songs"); }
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
        // A renamed song can also go without its new name, which another program's library may list.
        let renamed = plan.moves.iter().any(|(_, to)| Path::new(to) == path);
        let bytes = plan.old.get(&path).or_else(|| if renamed { plan.new.get(&path) } else { None })?;
        whole.insert(path.clone(), Thing::File { bytes: Arc::new(bytes.clone()), time: OLD });
    }
    which(&whole, plan).is_ok_and(|set| set.starts_with("old")).then(|| said.to_owned())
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
    /// What the recovery that was pulled had said by then: it takes its note off the stick as it says it.
    #[serde(default)]
    told: Vec<String>,
}

impl Pull {
    /// The stick as it was when the recovery of another pull was pulled in turn, `at` one of its steps.
    fn again(state: State, trail: String, at: &str, said: &[String]) -> Self {
        Self { state, trail, told: if at.contains(" remove .rbxport-lost-") { said.to_vec() } else { Vec::new() } }
    }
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
        found.next = vec![(stick.state(), String::new())];
        return found;
    }
    let left = stick.state();
    found.next = vec![(left.clone(), String::new())];
    let told = [&pull.told[..], &said.1].concat();
    if let Err(mixed) = which(&left, plan) {
        match named(&told, &left, plan) {
            Some(lost) => found.named = Some(lost),
            None => found.wrong.push(format!("{}: {mixed}", if told.is_empty() { "mixed, and said nothing" } else { "mixed, and said so" })),
        }
    }
    found.wrong.extend(guests_gone(&pull.state, &left).into_iter().chain(one_place(&left, plan, None)).map(|why| format!("after recovery, {why}")));
    // Whoever wrote the libraries last, their songs are there. `which` leaves out a library that is another program's.
    if let (Err(why), None) = (plays(plan, |path| bytes_at(&left, path)), &found.named) { found.wrong.push(format!("after recovery, {why}")); }
    for library in LIBRARIES {
        let [was, is] = [&pull.state, &left].map(|state| bytes_at(state, Path::new(library)));
        if was.as_ref().is_some_and(|bytes| bytes.starts_with(b"their ")) && was != is { found.wrong.push(format!("another program's {library} is gone")); }
    }
    // SQLite replays the log it finds beside a database, whoever wrote either.
    if bytes_at(&left, Path::new(LIBRARIES[0])).is_some_and(|bytes| bytes.starts_with(b"their ")) {
        for log in LOGS {
            let [was, is] = [&pull.state, &left].map(|state| bytes_at(state, Path::new(log)));
            if was != is { found.wrong.push(format!("{log} is {} beside another program's database", if is.is_some() { "back" } else { "gone" })); }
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
            found.wrong.extend(guests_gone(&left, &last).into_iter().filter(|gone| gone.contains("/guest ")).chain(one_place(&last, plan, Some(&left))).map(|why| format!("after the next sync, {why}")));
            if which(&last, plan) != Ok("new") && which(&last, plan) != Ok("old") || bytes_at(&last, Path::new(LIBRARIES[1])) != Some(b"new export pdb".to_vec()) {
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
    if plan.full && why.contains(" (old") && why.contains("lists Contents/A/before.mp3, which is None") {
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
        for library in LIBRARIES {
            if let Some(state) = rewritten(&state, &[library], LATE, false) { pulls.push(Pull { state, trail: format!("{at}, then {library} rewritten"), told: Vec::new() }); }
        }
        let both = rewritten(&state, &LIBRARIES, LATE, false);
        if let Some(state) = rewritten(&state, &LIBRARIES, NO_CLOCK, false) { pulls.push(Pull { state, trail: format!("{at}, then both libraries rewritten by a player without a clock"), told: Vec::new() }); }
        for (time, by) in [(LATE, ""), (NO_CLOCK, " by a player without a clock")] {
            if let Some(state) = rewritten(&state, &LIBRARIES, time, true) { pulls.push(Pull { state, trail: format!("{at}, then both libraries made shorter{by}"), told: Vec::new() }); }
        }
        // rekordbox writes both as soon as it sees the stick, and it can add songs.
        if let Some(state) = both.as_ref().and_then(|state| with_guests(state, false)) { pulls.push(Pull { state, trail: format!("{at}, then both libraries rewritten and songs added"), told: Vec::new() }); }
        for (over, what) in [(false, "songs added"), (true, "songs written over")] {
            let Some(state) = with_guests(&state, over) else { continue };
            pulls.extend(mounted(&state).into_iter().map(|(state, how)| Pull { state, trail: format!("{at}, then {what}{how}"), told: Vec::new() }));
            pulls.push(Pull { state, trail: format!("{at}, then {what}"), told: Vec::new() });
        }
        if let Some(state) = both { pulls.push(Pull { state, trail: format!("{at}, then both libraries rewritten"), told: Vec::new() }); }
        // The FAT32 driver of macOS 15 gives files a later time for some seconds after a sync.
        let mut later = state.clone();
        for (path, thing) in &mut later {
            if let (false, Thing::File { time, .. }) = (ours(path), thing) { if *time == STAGED { *time = LATE; } }
        }
        if later != state { pulls.push(Pull { state: later, trail: format!("{at}, times moved"), told: Vec::new() }); }
        pulls.extend(mounted(&state).into_iter().map(|(state, how)| Pull { state, trail: format!("{at}{how}"), told: Vec::new() }));
        pulls.extend(cut(&state, plan).into_iter().map(|(state, how)| Pull { state, trail: format!("{at}{how}"), told: Vec::new() }));
        pulls.push(Pull { state, trail: at, told: Vec::new() });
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
        for pull in all.iter().filter(|pull| !["repaired", "cut to half"].iter().any(|how| pull.trail.contains(how))) {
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
    if !state.iter().any(|(path, thing)| matches!(thing, Thing::SameFile(real) | Thing::SameFolder(real) if aside(real)) || aside(path) && guest_of(path).is_some()) { state.retain(|path, _| !aside(path)); }
}

/// What is free on a stick without room, by what a publication already keeps on it.
fn room(plan: &Plan, state: &State) -> Option<usize> {
    let kept = |path: &Path| path.iter().any(|part| part == ".previous" || [".spare-", ".outgoing-"].iter().any(|start| part.to_string_lossy().starts_with(start)));
    let taken: usize = state.iter().map(|(path, thing)| if let (true, Thing::File { bytes, .. }) = (kept(path) && !path.ends_with("manifest.json"), thing) { weight(bytes) } else { 0 }).sum();
    let libraries: usize = LIBRARIES.iter().filter_map(|library| plan.old.get(Path::new(library))).map(|bytes| weight(bytes)).sum();
    plan.full.then(|| libraries.saturating_sub(taken))
}

fn mark(state: &State) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::hash::DefaultHasher::new();
    state.hash(&mut hasher);
    hasher.finish()
}

/// The other ways a pulled stick can look once it is plugged into a Mac.
///
/// Repairing FAT32, the second name `fsck_msdos` meets for one place is cut to no bytes, or removed when it is a folder
/// (`remove_or_truncate` in lib_fsck_msdos/dir.c). `fsck_exfat` does the same, as tried on images with macOS 26. Which
/// name is second depends on the order of the folders, so both ways are tried.
fn mounted(state: &State) -> Vec<(State, &'static str)> {
    if !state.values().any(|thing| matches!(thing, Thing::SameFile(_) | Thing::SameFolder(_) | Thing::Scrap(_))) { return Vec::new(); }
    vec![(repaired(state, true), ", repaired"), (repaired(state, false), ", repaired the other way")]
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
                if path != winner { empty(time) } else { Thing::File { bytes, time } }
            }
            (Thing::Folder, _) => Thing::Folder,
            _ => empty(LATE),
        });
    }
    // What was in a folder that went is gone too.
    let whole = |path: &Path| path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()).all(|folder| done.contains_key(folder));
    done.iter().filter(|(path, _)| whole(path)).map(|(path, thing)| (path.clone(), thing.clone())).collect()
}


#[derive(serde::Serialize, serde::Deserialize)]
struct Row { mark: String, trail: String, wrong: Vec<String>, named: Option<String>, limit: Option<String>, refused: Option<Refused>, files: Vec<(String, String)> }

/// A stick that recovery refuses for good: which set it had and whether that played, before and after, and what a sync does once the journal is deleted by hand.
#[derive(serde::Serialize, serde::Deserialize)]
struct Refused { before: String, plays_before: String, after: String, plays_after: String, by_hand: String, sync: String }

fn set_of(state: &State, plan: &Plan) -> String { which(state, plan).map_or_else(|why| why, str::to_owned) }

fn playing(state: &State, plan: &Plan) -> String { plays(plan, |path| bytes_at(state, path)).err().unwrap_or_default() }

/// How this version leaves these sticks, and the ones it refuses as they are then.
fn rows(plan: &Plan, pulls: &[Pull]) -> (Vec<Row>, Vec<Pull>) {
    let (clock, limit) = (std::time::Instant::now(), std::time::Duration::from_secs(300));
    let (out, next) = (Mutex::new((Vec::new(), Vec::new())), std::sync::atomic::AtomicUsize::new(0));
    std::thread::scope(|scope| for _ in 0..8 {
        scope.spawn(|| while clock.elapsed() < limit {
            let Some(pull) = pulls.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) else { break };
            // Nothing is left out because another stick ended like this one.
            let mut found = follow(pull, plan, false, false, &Mutex::new(HashSet::new()));
            let after = found.next.pop();
            let files = after.iter().flat_map(|(state, _)| state.keys().filter(|path| !path.starts_with(JOURNAL)).filter_map(|path| Some((path.to_string_lossy().into_owned(), String::from_utf8_lossy(&bytes_at(state, path)?).into_owned())))).collect();
            let left = after.filter(|_| found.wrong.iter().any(|why| why.starts_with("refuses for good"))).map(|(state, _)| state);
            let refused = left.as_ref().map(|left| {
                let folder = tempfile::tempdir().unwrap();
                let root = folder.path().canonicalize().unwrap();
                let mut stick = Stick::lay_out(&root, left);
                (stick.room, stick.watch, stick.intent) = (Some(1000), false, LATE + 2000);
                let (gone, stick) = on(stick, || std::fs::remove_dir_all(root.join(JOURNAL)));
                let by_hand = gone.map_or_else(|error| format!("cannot be deleted: {error}"), |()| playing(&stick.state(), plan));
                let (done, stick) = on(stick, || sync(&root, plan, &[], false));
                let sync = done.map_or_else(|error| format!("the sync fails: {error}"), |()| set_of(&stick.state(), plan));
                Refused { before: set_of(&pull.state, plan), plays_before: playing(&pull.state, plan), after: set_of(left, plan), plays_after: playing(left, plan), by_hand, sync }
            });
            let mut out = out.lock().unwrap();
            out.0.push(Row { mark: mark(&pull.state).to_string(), trail: pull.trail.clone(), wrong: found.wrong, named: found.named, limit: found.limit.map(str::to_owned), refused, files });
            if let Some(state) = left { out.1.push(Pull { state, trail: format!("{}, given up", pull.trail), told: Vec::new() }); }
        });
    });
    out.into_inner().unwrap()
}

fn save<T: serde::Serialize>(plan: &Plan, what: &str, value: &T) {
    std::fs::write(format!("/tmp/rbx-both-{}-{what}.json", plan.name.replace(' ', "-")), serde_json::to_vec(value).unwrap()).unwrap();
}

/// How this version leaves the stored sticks of the released one.
#[test]
fn both_versions_on_the_same_pulled_sticks() {
    for plan in plans() {
        let name = plan.name.replace(' ', "-");
        let pulls: Vec<Pull> = serde_json::from_slice(&std::fs::read(format!("/tmp/rbx-both-{name}-sample.json")).unwrap()).unwrap();
        let (rows, _) = rows(&plan, &pulls);
        eprintln!("BOTH {}, old: {} of {}", plan.name, rows.len(), pulls.len());
        save(&plan, "sample-old", &rows);
    }
}
