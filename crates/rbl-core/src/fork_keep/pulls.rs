//! Every state a pull can leave a stick in, and what recovery makes of each.
//!
//! A real publication runs on a [`Stick`], which lists the states. Each is
//! laid out, recovered as the exporter does it, and synced again. The states
//! a pull during that recovery can leave are treated the same way in turn.
//!
//! `PULLS=2` also pulls the stick during that recovery, and `PULLS=3` during
//! the one after it as well. Those take long: see `SECONDS` and `SAVE`.
//! Each plan is there twice, as on exFAT and as on FAT, where a new folder is made in the folder it is for.
//!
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
use std::sync::{Arc, Mutex, OnceLock};

use super::stick::{on, set_time, weight, State, Stick, Thing, LATE, OLD, STAGED};
use super::beside::{self, is_unnamed_folder};
use crate::durable::{back_without, is_device_changed, Publication};

const JOURNAL: &str = ".rbxport-publication";
const RECORD: &str = "PIONEER/rbxport/manifest.json";
const LIBRARIES: [&str; 2] = ["PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/export.pdb"];
const LOGS: [&str; 2] = ["PIONEER/rekordbox/exportLibrary.db-wal", "PIONEER/rekordbox/exportLibrary.db-shm"];
const COVER: &str = "PIONEER/Artwork/00001/a1.jpg";

type Files = BTreeMap<PathBuf, Vec<u8>>;

/// One sync: what was on the stick, and what is to be.
struct Plan {
    name: String,
    old: Files,
    new: Files,
    moves: Vec<(&'static str, &'static str)>,
    /// The stick has room for a second copy of the libraries, and of nothing else.
    full: bool,
    /// An edit of the stick itself: no record, and nothing to verify.
    edit: bool,
    /// Each folder notes the one it was made in.
    fat: bool,
    /// A folder as the publication spells it for [`Self::OTHER`], and as the stick has it: tags write an artist in more
    /// than one way. That song is then not known as new in there, and the folder can't move whole.
    spelled: Option<[&'static str; 2]>,
}

impl Plan {
    const OTHER: &str = "Contents/N/Album/two.mp3";

    /// Until this goes out of scope, the stick is one of this plan's kind.
    fn kind(&self) -> (beside::tests::Until, super::stick::Until) {
        (beside::tests::on_fat(self.fat), super::stick::spelled(self.spelled))
    }

    /// `path` as the publication has it.
    fn spell(&self, path: &Path) -> PathBuf {
        match self.spelled {
            Some([other, here]) if path == Path::new(Self::OTHER) => Self::OTHER.replace(here, other).into(),
            _ => path.to_owned(),
        }
    }
}

fn files(list: &[(&str, &str)]) -> Files {
    list.iter().map(|(path, text)| (PathBuf::from(path), text.as_bytes().to_vec())).collect()
}

fn plans() -> Vec<Plan> {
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
    [false, true].into_iter().flat_map(|fat| {
        let (old, new, moves, plan) = (old.clone(), new.clone(), moves.clone(), |name: &str| if fat { format!("{name}{ON_FAT}") } else { name.to_owned() });
        [
            Plan { name: plan("a sync"), old: old.clone(), new: new.clone(), moves: moves.clone(), full: false, edit: false, fat, spelled: None },
            Plan { name: plan("a sync without room"), old: old.clone(), new: new.clone(), moves: moves.clone(), full: true, edit: false, fat, spelled: None },
            Plan { name: plan("a first sync"), old: Files::new(), new: new.clone(), moves: Vec::new(), full: false, edit: false, fat, spelled: None },
            Plan { name: plan("an edit"), old: old.clone(), new: edited.clone(), moves: Vec::new(), full: false, edit: true, fat, spelled: None },
            Plan { name: plan("a sync of two spellings"), old, new, moves, full: false, edit: false, fat, spelled: Some(["Contents/n", "Contents/N"]) },
        ]
    }).filter(|plan| plan.fat || plan.spelled.is_none()).collect()
}

/// Added to the name of a plan where each new folder is made in the folder it is for (`beside.rs`).
const ON_FAT: &str = ", on FAT";

/// The plan of this name, both ways.
fn both(name: &str) -> Vec<Plan> {
    plans().into_iter().filter(|plan| plan.name.strip_suffix(ON_FAT).unwrap_or(&plan.name) == name).collect()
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

/// rbxport's own names beside the library, and in it: a new folder that waits for its name.
fn ours(path: &Path) -> bool {
    path.iter().any(is_unnamed_folder) ||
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
            thing if thing.is_folder() && !over => put(guest(path), b"guest".to_vec()),
            Thing::SameFolder(real) => for (at, thing) in state.iter().filter(|(at, _)| at.starts_with(real)) {
                match thing {
                    thing if thing.is_folder() && !over => put(at.join(guest(&path.join(at.strip_prefix(real).unwrap())).file_name().unwrap()), b"guest".to_vec()),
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
/// its name in the stage or beside it, which a pull left it as well. Nothing of ours is in it, and the next sync parts the two.
fn early(state: &State, plan: &Plan, path: &Path, real: &Path) -> bool {
    let staged = real.parent().is_some_and(|stage| stage.to_string_lossy().starts_with(".rbxport-staging-") && stage.components().count() == 1);
    let waited = state.keys().any(|path| path.to_string_lossy().starts_with(".rbxport-staging-")) && real.parent() == path.parent() && real.file_name().is_some_and(is_unnamed_folder);
    plan.old.is_empty() && ["Contents", "PIONEER", "PIONEER/rekordbox"].iter().any(|made| path == Path::new(made))
        && (staged && real.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".folder-")) || waited)
        && state.iter().all(|(at, thing)| !at.starts_with(real) || thing.is_folder() || is_theirs(at, thing))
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
    let _kind = plan.kind();
    let (new, full) = (&plan.new, plan.full);
    let publication = Publication::new(root, JOURNAL)?;
    if !plan.edit { publication.make_folders(&["Contents", "PIONEER/rekordbox"].map(Path::new))?; }
    let mut there = Files::new();
    walk(root, Path::new(""), &mut there);
    there.retain(|path, _| guest_of(path).is_none());
    let moved: BTreeSet<PathBuf> = moves.iter().map(|(_, to)| PathBuf::from(to)).collect();
    let mut paths = Vec::new();
    let staged: Vec<_> = new.iter().filter(|(path, bytes)| !moved.contains(*path) && (whole && **path == Path::new(COVER) || there.get(*path) != Some(bytes))).collect();
    // The exporter knows all but some folders of covers before it stages the first song.
    publication.stage_folders(staged.iter().filter(|(path, _)| **path != Path::new(COVER)).map(|(path, _)| plan.spell(path).parent().unwrap().to_owned()))?;
    for (path, bytes) in staged {
        let path = &plan.spell(path);
        publication.stage_folder(publication.stage().join(path).parent().unwrap())?;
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
    if plan.edit { return publication.commit(&paths); }
    publication.commit_retained_staged_checked(&paths, &BTreeSet::new(), || std::io::Result::Ok(()))?;
    publication.seal(Path::new(RECORD), &sealed(new))?;
    publication.finalize()?;
    // The exporter takes the folders away that this emptied.
    for path in paths.iter().filter(|path| !new.keys().any(|new| plan.spell(new) == **path)) {
        for folder in path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) { if std::fs::remove_dir(root.join(folder)).is_err() { break; } }
    }
    Ok(())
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
    let _kind = plan.kind();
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
    for (path, thing) in state.iter().filter(|(path, thing)| !ours(path) && !thing.is_folder()) {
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
    let of = |said: &'_ String, start: &str, end: &str| said.strip_prefix(start)?.strip_suffix(end).map(str::to_owned);
    // Where only covers are named, either set can be there.
    let (said, covers) = said.iter().find_map(|said| of(said, "The previous library is back, without ", ". Sync again to write what is missing").map(|said| (said, false))
        .or_else(|| of(said, "An interrupted sync may have left an older cover, or none, at ", ". Sync again to write it").map(|said| (said, true))))?;
    let mut whole = left.clone();
    for path in said.split(", ").map(PathBuf::from) {
        let there = bytes_at(left, &path);
        if there.is_some() && there.as_ref() != plan.new.get(&path) || whole.contains_key(&path) && there.is_none() { return None; }
        // A renamed song can also go without its new name, which another program's library may list.
        let renamed = plan.moves.iter().any(|(_, to)| Path::new(to) == path);
        let bytes = plan.old.get(&path).or_else(|| if renamed { plan.new.get(&path) } else { None })?;
        whole.insert(path.clone(), Thing::File { bytes: Arc::new(bytes.clone()), time: OLD });
    }
    which(&whole, plan).is_ok_and(|set| covers || set.starts_with("old")).then_some(said)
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

#[derive(Clone, serde::Serialize, serde::Deserialize)]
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
    super::cut_is_told_by(is_cut);
    let mut found = Found::default();
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &pull.state);
    (stick.room, stick.watch, stick.intent, stick.fat) = (room(plan, &pull.state), watch, LATE + 1000, plan.fat);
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
            // One that a repair cut to nothing has nothing to replay, and is as good as gone.
            let [was, is] = [&pull.state, &left].map(|state| bytes_at(state, Path::new(log)).filter(|bytes| !bytes.is_empty()));
            if was != is { found.wrong.push(format!("{log} is {} beside another program's database", if is.is_some() { "back" } else { "gone" })); }
        }
    }
    if left.keys().any(|path| path == Path::new(JOURNAL)) { found.wrong.push("the journal is still there".into()); }
    found.wrong.append(&mut stick.harm);
    // A repair writes where each folder is then, and that one can still move: known.
    let astray = |stick: &Stick| if plan.fat && !pull.trail.contains("repaired") { stick.astray() } else { Vec::new() };
    found.wrong.extend(astray(&stick).iter().map(|folder| format!("after recovery, {} says it is elsewhere", folder.display())));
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
            found.wrong.extend(astray(&stick).iter().map(|folder| format!("after the next sync, {} says it is elsewhere", folder.display())));
            found.wrong.extend(guests_gone(&left, &last).into_iter().filter(|gone| gone.contains("/guest ")).chain(one_place(&last, plan, Some(&left))).map(|why| format!("after the next sync, {why}")));
            if which(&last, plan) != Ok("new") && which(&last, plan) != Ok("old") || bytes_at(&last, Path::new(LIBRARIES[1])) != Some(b"new export pdb".to_vec()) {
                found.wrong.push(format!("the next sync leaves {:?}", which(&last, plan)));
            }
            for path in last.keys().filter(|path| path.components().count() == 1 && ours(path)) {
                let name = path.to_string_lossy();
                // What a repair makes of a stage that was just being made: a name, and nothing else. Upstream leaves it too.
                if name.starts_with(".rbxport-staging-") && matches!(&last[path], Thing::File { bytes, .. } if bytes.is_empty()) { continue; }
                if !is_unnamed_folder(path.as_os_str()) && !name.starts_with(".rbxport-damaged-") && !name.starts_with(".rbxport-write") && !last.iter().any(|(at, thing)| at.starts_with(path) && matches!(thing, Thing::Scrap(_))) {
                    found.wrong.push(format!("the next sync leaves {name}"));
                }
            }
            // Its files would go with the next repair.
            for (path, _) in last.iter().filter(|(path, thing)| !ours(path) && **thing == Thing::Hollow) { found.wrong.push(format!("after the next sync, {} has no list", path.display())); }
            // Only a scrap has to stay, for a repair of the stick.
            for (path, _) in last.iter().filter(|(path, thing)| path.file_name().is_some_and(is_unnamed_folder) && !aside(path) && !matches!(thing, Thing::Scrap(_))) {
                found.wrong.push(format!("the next sync leaves {}", path.display()));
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

/// What [`each_pull`] gives for `plan`, made once however many tests ask. Each gets a copy of its own.
fn pulled(plan: &Plan) -> Vec<Pull> {
    static MADE: Mutex<BTreeMap<String, Arc<OnceLock<Vec<Pull>>>>> = Mutex::new(BTreeMap::new());
    let made = Arc::clone(MADE.lock().unwrap().entry(plan.name.clone()).or_default());
    made.get_or_init(|| each_pull(plan)).clone()
}

/// The states after a pull during the sync itself, and those where another program wrote to the stick since.
fn each_pull(plan: &Plan) -> Vec<Pull> {
    let state = before(plan);
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let mut stick = Stick::lay_out(&root, &state);
    (stick.room, stick.watch, stick.watch_from, stick.fat) = (room(plan, &state), true, None, plan.fat);
    let (synced, stick) = on(stick, || sync(&root, plan, &plan.moves, true));
    synced.unwrap();
    assert_eq!(which(&stick.state(), plan), Ok("new"));
    assert_eq!(stick.harm, Vec::<String>::new());
    // What a Mac's own check looks for on FAT. Elsewhere no folder notes the one it is in.
    if plan.fat { assert_eq!(stick.astray(), Vec::<PathBuf>::new(), "made in one folder and moved to another"); }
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
        // Another program makes a folder that is still to come.
        let appeared = Path::new("Contents/N");
        if plan.fat && plan.new.keys().any(|path| path.starts_with(appeared)) && state.get(Path::new("Contents")).is_some_and(Thing::is_folder) && !state.contains_key(appeared) {
            let mut state = state.clone();
            state.insert(appeared.to_owned(), Thing::Folder);
            state.insert(guest(appeared), Thing::File { bytes: Arc::new(b"guest".to_vec()), time: LATE });
            pulls.push(Pull { state, trail: format!("{at}, then a folder appeared"), told: Vec::new() });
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
    let all = pulls.iter().fold(0_u64, |all, pull| { use std::hash::{Hash as _, Hasher as _}; let mut one = std::hash::DefaultHasher::new(); (all, mark(&pull.state), &pull.trail).hash(&mut one); one.finish() });
    eprintln!("MADE {}: {} states, {all:016x}", plan.name, pulls.len());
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
/// Repairing FAT32, the second name `fsck_msdos` meets for one place is cut to no bytes, or removed when it is a folder
/// (`remove_or_truncate` in lib_fsck_msdos/dir.c). `fsck_exfat` does the same, as tried on images with macOS 26. Which
/// name is second depends on the order of the folders, so both ways are tried. A folder without its list becomes a file
/// without bytes (seen on an image that macOS 15.8.5 wrote, repaired with macOS 26.4).
fn mounted(state: &State) -> Vec<(State, &'static str)> {
    if !state.values().any(|thing| matches!(thing, Thing::SameFile(_) | Thing::SameFolder(_) | Thing::Scrap(_) | Thing::Hollow)) { return Vec::new(); }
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
            (Thing::Folder | Thing::Away(_), _) => Thing::Folder,
            _ => empty(LATE),
        });
    }
    // What was in a folder that went is gone too.
    let whole = |path: &Path| path.ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()).all(|folder| done.get(folder) == Some(&Thing::Folder));
    done.iter().filter(|(path, _)| whole(path)).map(|(path, thing)| (path.clone(), thing.clone())).collect()
}

#[test]
fn a_repaired_stick_has_one_whole_name_for_a_doubled_file() {
    let file = |text: &str| Thing::File { bytes: Arc::new(text.as_bytes().to_vec()), time: OLD };
    let state: State = [("a", Thing::Folder), ("a/x", file("song")), ("b", Thing::Folder), ("b/x", Thing::SameFile("a/x".into())), ("c", Thing::SameFolder("a".into())), ("d", Thing::Scrap(true)), ("e", Thing::Scrap(false)), ("f", Thing::Hollow), ("f/x", file("song")), ("g", Thing::Away("a".into()))]
        .into_iter().map(|(path, thing)| (PathBuf::from(path), thing)).collect();
    let list = |state: &State| state.iter().filter(|(path, thing)| **thing != Thing::Folder || path.starts_with("g")).map(|(path, thing)| format!("{} {}", path.display(), if let Thing::File { bytes, .. } = thing { bytes.len() } else { 99 })).collect::<Vec<_>>();
    assert_eq!(list(&repaired(&state, true)), ["a/x 4", "b/x 0", "e 0", "f 0", "g 99"]);
    assert_eq!(list(&repaired(&state, false)), ["b/x 0", "c/x 4", "e 0", "f 0", "g 99"]);
}

/// A pull can leave the old log under two names, and another program then write its library, with what is still only in
/// that log. A repair cuts one of the names. Where that is the library's, the library is without its log before recovery
/// starts. Recovery puts none back beside it, but keeps what the log says with all else that settling keeps.
#[test]
fn what_another_program_has_in_a_log_that_a_repair_cut_is_kept() {
    let (log, twin) = (Path::new(LOGS[0]), Path::new(JOURNAL).join(".previous").join(LOGS[0]));
    for plan in both("a sync") {
        let mut tried = BTreeSet::new();
        for pull in pulled(&plan).iter().filter(|pull| pull.trail.ends_with(", then both libraries rewritten")) {
            if pull.state.get(&twin) != Some(&Thing::SameFile(log.into())) && pull.state.get(log) != Some(&Thing::SameFile(twin.clone())) { continue; }
            let mut state = pull.state.clone();
            for name in [log, &twin] { if let Some(thing @ Thing::File { .. }) = state.get_mut(name) { *thing = Thing::File { bytes: Arc::new(b"their log".to_vec()), time: LATE }; } }
            for (state, how) in mounted(&state).into_iter().chain([(state, "")]) {
                let folder = tempfile::tempdir().unwrap();
                let root = folder.path().canonicalize().unwrap();
                let mut stick = Stick::lay_out(&root, &state);
                stick.watch = false;
                let (done, stick) = on(stick, || recover(&root, &plan, false, &mut false));
                done.unwrap();
                let (left, was) = (stick.state(), bytes_at(&state, log).unwrap());
                assert_eq!(bytes_at(&left, Path::new(LIBRARIES[0])), Some(b"their old library".to_vec()), "{}{how}", pull.trail);
                assert_eq!(bytes_at(&left, log), Some(was.clone()).filter(|was| !was.is_empty()), "{}{how}", pull.trail);
                assert!(left.keys().any(|path| bytes_at(&left, path).is_some_and(|bytes| bytes == b"their log")), "{}{how}: {left:?}", pull.trail);
                tried.insert(was);
            }
        }
        assert_eq!(tried.len(), 2, "{}: the log was cut in one case, and whole in another", plan.name);
    }
}

/// The record's folder is new on a stick whose first sync was pulled. Settling another program's
/// changes needs it before the record does, and a half-made one could never hold a record.
#[test]
fn settling_never_leaves_a_half_made_folder_where_the_record_goes() {
    for plan in both("a first sync") {
        let folder = Path::new("PIONEER/rbxport");
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        for pull in pulled(&plan).iter().filter(|pull| pull.trail.ends_with("rewritten") && !pull.state.contains_key(folder)) {
            tried += 1;
            for (state, at) in follow(pull, &plan, false, true, &synced).next {
                assert!(!matches!(state.get(folder), Some(Thing::Scrap(_))), "{} > {at}", pull.trail);
            }
        }
        assert!(tried > 0, "no pull left libraries without a record's folder");
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

/// macOS has folders at the top of a stick that nobody may list, and Finder leaves a file in each folder it shows.
#[test]
fn a_folder_of_the_library_is_parted_from_an_old_stage_beside_what_macos_puts_on_a_stick() {
    use std::os::unix::fs::PermissionsExt as _;
    for plan in both("a first sync") {
        let early = |pull: &Pull| !pull.trail.contains(", then ") && !pull.state.contains_key(Path::new(JOURNAL)) && pull.state.values().any(|thing| matches!(thing, Thing::SameFolder(_)));
        let mut tried = 0;
        for (pull, shown) in pulled(&plan).into_iter().filter(early).flat_map(|pull| [(pull.state.clone(), false), (pull.state, true)]) {
            let folder = tempfile::tempdir().unwrap();
            let root = folder.path().canonicalize().unwrap();
            let mut state = pull;
            state.insert(".Trashes".into(), Thing::Folder);
            let (name, staged) = state.iter().find_map(|(path, thing)| if let Thing::SameFolder(real) = thing { Some((path.clone(), real.clone())) } else { None }).unwrap();
            if shown { state.insert(staged.join(".DS_Store"), Thing::File { bytes: Arc::new(b"shown".to_vec()), time: LATE }); }
            let mut stick = Stick::lay_out(&root, &state);
            stick.watch = false;
            let mode = |mode| std::fs::set_permissions(root.join(".Trashes"), std::fs::Permissions::from_mode(mode)).unwrap();
            mode(0);
            let _kind = plan.kind();
            let (made, stick) = on(stick, || Publication::new(&root, JOURNAL).map(drop));
            mode(0o700);
            made.unwrap();
            let left = stick.state();
            assert_eq!(stick.harm, Vec::<String>::new(), "shown {shown}");
            assert!(!left.keys().any(|path| path.starts_with(&name) || path.starts_with(&staged)), "shown {shown}: {left:?}");
            assert!(left.iter().all(|(path, thing)| !matches!(thing, Thing::SameFolder(real) if !aside(path) || !aside(real))), "shown {shown}: {left:?}");
            tried += 1;
        }
        assert!(tried > 0, "no pull left one in its stage as well");
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

/// A new song can be lost on its way out of the journal. No library has changed by then, so one that another program
/// wrote since lists the old songs, and all goes back.
#[test]
fn a_song_lost_on_its_way_in_shows_that_a_changed_library_lists_the_old_songs() {
    for plan in plans().into_iter().filter(|plan| !plan.moves.is_empty()) {
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        for pull in pulled(&plan).iter().filter(|pull| pull.trail.contains(" rename to Contents/C") && pull.trail.ends_with("rewritten")) {
            tried += 1;
            assert_eq!(follow(pull, &plan, false, false, &synced).wrong, Vec::<String>::new(), "{}: {}", plan.name, pull.trail);
        }
        assert!(tried > 0, "{}", plan.name);
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

/// An export makes the folders of the library before it publishes anything. Nothing could be put in one half made.
#[test]
fn a_pull_never_leaves_a_folder_of_the_library_half_made() {
    for plan in both("a first sync") {
        let synced = Mutex::new(HashSet::new());
        let early: Vec<Pull> = pulled(&plan).into_iter().filter(|pull| !pull.state.contains_key(Path::new(JOURNAL))).collect();
        for name in ["Contents", "PIONEER", "PIONEER/rekordbox"].map(Path::new) {
            assert!(early.iter().any(|pull| pull.state.get(name) == Some(&Thing::Folder)), "{}", name.display());
            assert!(!early.iter().any(|pull| matches!(pull.state.get(name), Some(Thing::Scrap(_) | Thing::Hollow))), "{} is half made", name.display());
        }
        assert!(early.iter().any(|pull| pull.state.values().any(|thing| matches!(thing, Thing::SameFolder(_)))), "no pull left one in its stage as well");
        for pull in &early {
            let found = follow(pull, &plan, false, false, &synced);
            assert_eq!((found.tries, found.said, found.wrong), (1, Vec::new(), Vec::new()), "{}", pull.trail);
        }
    }
}

/// A new folder can be on the stick and still in the journal. What recovery made in it went with the journal,
/// and stopped that sync.
#[test]
fn a_new_folder_left_under_two_names_does_not_stop_the_next_sync() {
    for plan in both("a first sync") {
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        for pull in pulled(&plan).iter().filter(|pull| pull.state.values().any(|thing| matches!(thing, Thing::SameFolder(_)))) {
            tried += 1;
            let found = follow(pull, &plan, false, false, &synced);
            assert_eq!((found.tries, found.said, found.wrong), (1, Vec::new(), Vec::new()), "{}", pull.trail);
        }
        assert!(tried > 0, "no pull left a folder under two names");
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

/// The pulls that `pick` takes, each followed by a second pull at any moment of the recovery. Before the next one a Mac
/// can repair the stick, or another program write its libraries.
/// The model does the same for every pull, but takes hours.
fn pulled_again(of: impl Fn(&Plan) -> bool, pick: impl Fn(&Pull) -> bool) {
    assert_eq!(pulled_again_but(of, pick, |_, _, _| None), 0);
}

/// As [`pulled_again`]. `known` says of a stick before and after a repair which folder alone may lack its songs until a
/// sync brings them. Gives how many such sticks there were.
fn pulled_again_but(of: impl Fn(&Plan) -> bool, pick: impl Fn(&Pull) -> bool, known: impl Fn(&Plan, &State, &State) -> Option<&'static str>) -> usize {
    let mut limits = 0;
    for plan in plans().into_iter().filter(of) {
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        let mut wrong = BTreeMap::<String, Vec<String>>::new();
        for pull in pulled(&plan).iter().filter(|pull| pick(pull)) {
            let first = follow(pull, &plan, false, true, &synced);
            for (state, at) in first.next {
                let theirs = rewritten(&state, &LIBRARIES, LATE, false).map(|state| (state, ", then both libraries rewritten"));
                let before = state.clone();
                for (state, how) in mounted(&state).into_iter().chain(theirs).chain([(state, "")]) {
                    tried += 1;
                    let trail = format!("{} > {at}{how}", pull.trail);
                    let without = known(&plan, &before, &state);
                    let (all, rest) = follow(&Pull::again(state, trail.clone(), &at, &first.said), &plan, false, false, &synced).wrong.into_iter().partition::<Vec<_>, _>(|why| without.is_some_and(|folder| only_lacks(folder, why)));
                    limits += usize::from(!all.is_empty());
                    for why in rest { wrong.entry(why).or_default().push(trail.clone()); }
                }
            }
        }
        assert!(tried > 0, "{}: no such pull", plan.name);
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
        assert!(wrong.is_empty(), "{}, {tried} tried: {:#?}", plan.name, wrong.iter().map(|(why, trails)| (trails.len(), why, &trails[0])).collect::<Vec<_>>());
    }
    limits
}

/// Known, see "Left on a pulled stick" in FORK.md: the new folder of two spellings, when all of this comes together. A pull
/// left it under two names, another program put a song in it, and so recovery only put its second name aside. Our songs
/// went into it after that, one by one. Recovery was pulled as well, and then a repair took the library's name of it.
/// All that was in it is still there under the other name.
fn repair_took_it(plan: &Plan, before: &State, after: &State) -> Option<&'static str> {
    let folder = plan.spelled?[1];
    let at = Path::new(folder);
    let two_names = before.iter().any(|(path, thing)| matches!(thing, Thing::SameFolder(real) if path == at && aside(real) && real.ends_with(at) || real == at && aside(path) && path.ends_with(at)));
    let theirs = |path: &PathBuf| aside(path) && path.parent().is_some_and(|there| there.ends_with(at)) && guest_of(path).is_some_and(|given| given == at);
    (two_names && !after.contains_key(at) && after.keys().any(theirs)).then_some(folder)
}

/// Whether `why`, from [`follow`], says no more than that songs in `folder` are missing until the next sync, or the one
/// after it. That the sync which brings them goes through and leaves the whole set is never let off.
fn only_lacks(folder: &str, why: &str) -> bool {
    let inside = |path: &str| Path::new(path).starts_with(folder);
    if let Some(all) = why.strip_prefix("mixed, and said nothing: not new: ") { return all.split(", ").all(|one| one.strip_suffix(" is missing").is_some_and(inside)); }
    if let Some((_, song)) = why.strip_prefix("after recovery, ").and_then(|why| why.split_once(" (new library) lists ")) { return song.strip_suffix(", which is None").is_some_and(inside); }
    let image = why.strip_prefix("one more sync is not enough: Missing publication image ").and_then(|why| why.split_once("; the previous file was restored"));
    image.is_some_and(|(path, more)| inside(path) && (more.is_empty() || more.starts_with(" THEN The previous library is back, without ")))
}

/// A journal says which folders in it may move whole. One of an older version doesn't, and a drive can lose half of that
/// note. No folder moves whole then, and the rest goes on as ever.
#[test]
fn a_journal_that_does_not_say_which_folders_move_whole_goes_on_file_by_file() {
    let list = Path::new(JOURNAL).join(beside::HOME);
    for plan in plans().into_iter().filter(|plan| plan.fat) {
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        for pull in pulled(&plan).into_iter().filter(|pull| !pull.trail.contains(", then ") && !pull.trail.contains("times")) {
            let Some(Thing::File { bytes, time }) = pull.state.get(&list).cloned() else { continue };
            for half in [false, true] {
                let mut state = pull.state.clone();
                if half { state.insert(list.clone(), Thing::File { bytes: Arc::new(bytes[..bytes.len() / 2].to_vec()), time }); } else { state.remove(&list); }
                tried += 1;
                assert_eq!(follow(&Pull { state, trail: pull.trail.clone(), told: Vec::new() }, &plan, false, false, &synced).wrong, Vec::<String>::new(), "{}, half {half}: {}", plan.name, pull.trail);
            }
        }
        // An edit brings no new folder.
        assert!(tried > 0 || plan.edit, "{}", plan.name);
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

/// Every folder that recovery makes can be there without its list when that is pulled, and a repair then puts a file
/// without bytes in its place. All pulls of the sync are followed, and of those of the recovery the ones with such a folder.
#[test]
fn a_file_that_a_repair_puts_in_place_of_a_folder_stops_no_recovery() {
    let plans: Vec<Plan> = plans().into_iter().filter(|plan| plan.fat).collect();
    let wrong = Mutex::new(BTreeMap::<String, Vec<String>>::new());
    std::thread::scope(|scope| for plan in &plans {
        let wrong = &wrong;
        scope.spawn(move || {
            let (synced, mut seen, mut made) = (Mutex::new(HashSet::new()), HashSet::new(), BTreeSet::new());
            for pull in pulled(plan).iter().filter(|pull| !pull.trail.contains("times") && (!pull.trail.contains(", then ") || pull.trail.ends_with(", then both libraries rewritten"))) {
                let first = follow(pull, plan, false, true, &synced);
                for (state, at) in first.next.into_iter().filter(|(state, _)| state.values().any(|thing| *thing == Thing::Hollow)) {
                    made.extend(state.iter().filter(|(_, thing)| **thing == Thing::Hollow).map(|(path, _)| path.clone()));
                    for (state, how) in mounted(&state).into_iter().chain([(state, "")]) {
                        if !seen.insert(mark(&state)) { continue; }
                        let trail = format!("{} > {at}{how}", pull.trail);
                        for why in follow(&Pull::again(state, trail.clone(), &at, &first.said), plan, false, false, &synced).wrong { wrong.lock().unwrap().entry(format!("{}: {why}", plan.name)).or_default().push(trail.clone()); }
                    }
                }
            }
            eprintln!("{}: {} sticks, each repaired with a file for one or more of {made:?}", plan.name, seen.len());
            assert!(!seen.is_empty(), "{}", plan.name);
        });
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(wrong.is_empty(), "{:#?}", wrong.iter().map(|(why, trails)| (trails.len(), why, trails.iter().min_by_key(|trail| trail.len()))).collect::<Vec<_>>());
}

/// On FAT a new folder has two names on its way to the stage and on its way back, and one made on the stick has two when
/// it takes its real name.
#[test]
fn a_folder_that_waits_for_its_name_gives_way_when_recovery_is_pulled_too() {
    let waits = |path: &Path| path.file_name().is_some_and(is_unnamed_folder);
    let two = |pull: &Pull, one: &dyn Fn(&Path) -> bool, other: &dyn Fn(&Path) -> bool| pull.state.iter().any(|(path, thing)| matches!(thing, Thing::SameFolder(real) if one(path) && other(real) || one(real) && other(path)));
    let staged = |path: &Path| path.iter().next().is_some_and(|name| name.to_string_lossy().starts_with(".rbxport-staging-"));
    let to_stage = |pull: &Pull| two(pull, &waits, &staged);
    let to_library = |pull: &Pull| two(pull, &waits, &|path| !ours(path));
    let back = |pull: &Pull| two(pull, &|path| path.starts_with(JOURNAL), &|path| !ours(path));
    let scrap = |pull: &Pull| pull.state.iter().any(|(path, thing)| waits(path) && matches!(thing, Thing::Scrap(_)));
    // All others are the same, after a repair or another program. With those this takes eight minutes: without `plain` it
    // passed whole on 2026-12-25 (commit ea6a141e).
    let plain = |pick: &dyn Fn(&Pull) -> bool, pull: &Pull| !pull.trail.contains(", then ") && pick(pull);
    pulled_again(|plan| plan.fat && !plan.edit, |pull| plain(&to_stage, pull));
    // Folders are made in the library before a first sync, and for a renamed song that the stick has no room for twice.
    pulled_again(|plan| plan.fat && !plan.edit && (plan.old.is_empty() || plan.full), |pull| plain(&to_library, pull));
    pulled_again(|plan| plan.fat && !plan.edit, |pull| plain(&back, pull));
    pulled_again(|plan| plan.fat && !plan.edit, |pull| plain(&scrap, pull));
}

/// Whether nothing but the pull happened to a folder that has two names, at the top of the stick or below.
fn doubled(pull: &Pull, top: bool) -> bool {
    !pull.trail.contains(", then ") && !pull.trail.contains("times") && pull.state.iter().any(|(path, thing)| matches!(thing, Thing::SameFolder(_)) && (path.components().count() == 1) == top)
}

#[test]
fn a_new_folder_left_under_two_names_gives_way_when_recovery_is_pulled_too() {
    pulled_again(|plan| !plan.edit, |pull| doubled(pull, false));
}

/// Whether a new folder of the library has two names. The journal itself can have two as well.
fn new_folder_doubled(pull: &Pull) -> bool {
    pull.state.iter().any(|(path, thing)| matches!(thing, Thing::SameFolder(real) if !ours(path) || !ours(real)))
}

/// On macOS 15 nothing repairs a pulled stick, so another program can put songs in a new folder that has two names, and
/// write over what is in it. All of that stays, whatever recovery does with the folder, and also when that is pulled.
#[test]
fn what_another_program_puts_in_a_folder_with_two_names_stays() {
    let limits = pulled_again_but(|plan| !plan.edit, |pull| pull.trail.ends_with(", then songs added") && pull.state.values().any(|thing| matches!(thing, Thing::SameFolder(_))), repair_took_it);
    assert!(limits > 0, "no pull shows the limit any more");
    pulled_again(|plan| !plan.edit, |pull| pull.trail.ends_with("songs written over") && new_folder_doubled(pull));
}

/// A journal that an older version left does not say how long its files are. All in a folder with two names stays then,
/// ours too, until the next sync.
#[test]
fn what_another_program_puts_in_a_folder_stays_with_an_older_journal_too() {
    for plan in both("a sync") {
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        for mut pull in pulled(&plan).into_iter().filter(|pull| pull.trail.contains(", then songs ") && pull.state.values().any(|thing| matches!(thing, Thing::SameFolder(_)))) {
            let Some(Thing::File { bytes, .. }) = pull.state.get_mut(&Path::new(JOURNAL).join("publication.json")) else { continue };
            let mut entries: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_slice(bytes).unwrap();
            assert!(entries.iter_mut().filter_map(|entry| entry.remove("size")).count() > 0);
            *bytes = Arc::new(serde_json::to_vec(&entries).unwrap());
            tried += 1;
            let wrong: Vec<String> = follow(&pull, &plan, false, false, &synced).wrong.into_iter().filter(|why| !why.ends_with("are one") && !(why.starts_with("mixed, and said nothing: not old: ") && !why.contains("missing"))).collect();
            assert_eq!(wrong, Vec::<String>::new(), "{}", pull.trail);
        }
        assert!(tried > 0, "no pull left a folder under two names");
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

/// An older version's journal has accents apart from their letters, and a folder keeps the capitals it was made with. So
/// the names in the journal can differ from those on the stick, and still tell our songs from another program's.
#[test]
fn a_song_in_a_new_folder_is_told_however_the_journal_spells_its_name() {
    for plan in both("a sync") {
        let named = |path: &Path| PathBuf::from(path.to_str().unwrap().replace("Contents/N", "Contents/K\u{f6}ln"));
        let mut tried = 0;
        for pull in pulled(&plan).iter().filter(|pull| pull.trail.ends_with(", then songs added") && new_folder_doubled(pull) && pull.state.contains_key(Path::new("Contents/N"))) {
            for other in ["Ko\u{308}ln", "K\u{d6}LN"] {
                let mut state: State = pull.state.iter().map(|(path, thing)| (named(path), match thing {
                    Thing::SameFolder(real) => Thing::SameFolder(named(real)),
                    Thing::SameFile(real) => Thing::SameFile(named(real)),
                    other => other.clone(),
                })).collect();
                let Some(Thing::File { bytes, .. }) = state.get_mut(&Path::new(JOURNAL).join("publication.json")) else { continue };
                let mut entries: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_slice(bytes).unwrap();
                for entry in &mut entries {
                    let path = named(Path::new(entry["path"].as_str().unwrap())).to_str().unwrap().replace("K\u{f6}ln", other);
                    entry.insert("path".into(), path.into());
                    entry.remove("exact");
                }
                *bytes = Arc::new(serde_json::to_vec(&entries).unwrap());
                let folder = tempfile::tempdir().unwrap();
                let root = folder.path().canonicalize().unwrap();
                let mut stick = Stick::lay_out(&root, &state);
                stick.watch = false;
                let _fat = beside::tests::on_fat(plan.fat);
                let _spelled = super::stick::spelled(Some([other, "K\u{f6}ln"]));
                let (recovered, stick) = on(stick, || Publication::new(&root, JOURNAL).map(drop));
                recovered.unwrap();
                let left = stick.state();
                assert_eq!((stick.harm.clone(), guests_gone(&state, &left), one_place(&left, &plan, None)), Default::default(), "{other}: {}", pull.trail);
                // The rest was shown to be ours, so it went back.
                for song in ["Album/one.mp3", "Album/two.mp3"] { assert_eq!(bytes_at(&left, &Path::new("Contents/K\u{f6}ln").join(song)), None, "{other}: {}", pull.trail); }
                tried += 1;
            }
        }
        assert!(tried > 0, "no pull left the folder under two names");
        eprintln!("TRIED {:?} {} {tried}", std::thread::current().name(), plan.name);
    }
}

#[test]
fn a_journal_left_under_two_names_is_found_again_when_recovery_is_pulled_too() {
    pulled_again(|_| true, |pull| doubled(pull, true) && !new_folder_doubled(pull));
}

/// v1.14.1 moves a finished journal into a folder made for it. When the old name stayed as well, recovery deleted the journal by
/// that one, and its place counted as free under the other. The next sync then deleted by that whatever had come there.
#[test]
fn a_journal_that_an_older_version_finished_with_is_found_by_its_other_name() {
    for plan in plans() {
        let (synced, mut tried) = (Mutex::new(HashSet::new()), 0);
        for mut pull in pulled(&plan).into_iter().filter(|pull| doubled(pull, true)) {
            let Some(name) = pull.state.keys().find(|path| path.components().count() == 1 && path.to_string_lossy().starts_with(".rbxport-retired-")).cloned() else { continue };
            if !matches!(pull.state.remove(&name), Some(Thing::SameFolder(_))) { continue; }
            pull.state.insert(name.join("completed"), Thing::SameFolder(JOURNAL.into()));
            pull.state.insert(name, Thing::Folder);
            assert_eq!(follow(&pull, &plan, false, false, &synced).wrong, Vec::<String>::new(), "{}: {}", plan.name, pull.trail);
            tried += 1;
        }
        assert!(tried > 0, "{}: no such pull", plan.name);
    }
}

/// A sync pulled at its very end, whose libraries another program wrote then, or only have a late time in a journal of an older version.
/// Recovery takes the previous files that it keeps out of the journal, one by one, and is pulled in between. The next one must not stop
/// for want of one of them.
#[test]
fn a_recovery_pulled_while_it_puts_the_previous_files_by_is_finished_by_the_next() {
    let plans: Vec<Plan> = plans().into_iter().filter(|plan| ["a sync", "a sync, on FAT"].contains(&&*plan.name)).collect();
    std::thread::scope(|scope| for plan in &plans { for (older, end) in [(false, ", then both libraries rewritten"), (true, ", times moved")] {
        scope.spawn(move || {
            let (synced, mut tried, mut wrong) = (Mutex::new(HashSet::new()), 0, BTreeMap::<String, Vec<String>>::new());
            for mut pull in pulled(plan).into_iter().filter(|pull| pull.trail.contains(" rename to .rbxport-retired") && pull.trail.ends_with(end)) {
                for (path, thing) in &mut pull.state {
                    let Thing::File { bytes, .. } = thing else { continue };
                    if !older || !path.ends_with("publication.json") { continue; }
                    let mut entries: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_slice(bytes).unwrap();
                    for entry in &mut entries { entry.retain(|field, _| ["path", "present", "had_target", "exact"].contains(&field.as_str())); }
                    *bytes = Arc::new(serde_json::to_vec(&entries).unwrap());
                }
                let first = follow(&pull, plan, false, true, &synced);
                for why in &first.wrong { wrong.entry(why.clone()).or_default().push(pull.trail.clone()); }
                for (state, at) in first.next.into_iter().filter(|(_, at)| at.contains("/recovered-1/previous/")) {
                    for (state, how) in mounted(&state).into_iter().chain([(state, "")]) {
                        tried += 1;
                        let trail = format!("{} > {at}{how}", pull.trail);
                        for why in follow(&Pull::again(state, trail.clone(), &at, &first.said), plan, false, false, &synced).wrong { wrong.entry(why).or_default().push(trail.clone()); }
                    }
                }
            }
            eprintln!("{}, older: {older}: {tried} tried", plan.name);
            assert!(tried > 0, "{}, older: {older}: no such pull", plan.name);
            assert!(wrong.is_empty(), "{}, older: {older}: {:#?}", plan.name, wrong.iter().map(|(why, trails)| (trails.len(), why, &trails[0])).collect::<Vec<_>>());
        });
    } });
}

/// What settling another program's changes takes off the library goes to a folder of its own, file by file.
#[test]
fn a_file_that_settling_keeps_has_one_place_of_its_own_when_that_is_pulled_too() {
    pulled_again(|plan| !plan.edit && !plan.full && !plan.old.is_empty(), |pull| pull.trail.ends_with(", then both libraries rewritten") && pull.trail.contains(" rename to Contents/N"));
}

/// Without room for a copy of either, both are only renamed.
#[test]
fn a_song_and_a_cover_left_under_two_names_give_way_when_recovery_is_pulled_too() {
    for name in [" rename to Contents/C/after.mp3", " rename to .rbxport-publication/.previous/PIONEER/Artwork"] {
        pulled_again(|plan| plan.full, |pull| pull.trail.contains(name) && !pull.trail.contains(", then ") && !pull.trail.contains("times"));
    }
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
                        for said in &found.said { *work.0.said.entry(format!("{}{said}", if trail.ends_with("(refused)") { "when the new set is made not to verify: " } else { "" })).or_default() += 1; }
                        if let Some(reason) = found.limit { *work.0.limits.entry(format!("the next sync is refused, for {reason}")).or_default() += 1; }
                        for (mut state, at) in found.next {
                            forget_scraps(&mut state);
                            for (state, how) in mounted(&state).into_iter().chain([(state, "")]) {
                                if work.0.seen.insert(mark(&state)) { work.0.left.push_back(Pull::again(state, format!("{trail} > {at}{how}"), &at, &found.said)); }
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

/// Test only: the states of a plan are the same each time they are made, and so are those that every test is handed.
#[test]
fn proof_the_states_of_a_plan_are_the_same_each_time() {
    let left = Mutex::new(plans());
    let same = |a: &[Pull], b: &[Pull]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.state == b.state && a.trail == b.trail && a.told == b.told);
    std::thread::scope(|scope| for _ in 0..4 {
        scope.spawn(|| loop {
            let Some(plan) = ({ let next = left.lock().unwrap().pop(); next }) else { return };
            super::stick::WALKS.set((0, 0));
            let start = std::time::Instant::now();
            let first = each_pull(&plan);
            let (took, (asked, walked)) = (start.elapsed(), super::stick::WALKS.get());
            assert!(same(&first, &each_pull(&plan)), "{}: made again, they differ", plan.name);
            for _ in 0..2 { assert!(same(&first, &pulled(&plan)), "{}: handed out, they differ", plan.name); }
            eprintln!("PROOF {}: {} states, the list asked for {asked} times and made {walked} times, {:.1} s", plan.name, first.len(), took.as_secs_f64());
        });
    });
}
