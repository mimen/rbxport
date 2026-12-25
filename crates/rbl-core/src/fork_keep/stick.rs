//! A FAT stick that can be pulled, for `pulls.rs`.
//!
//! The code under test runs unchanged on a plain folder. Its system calls
//! come through here first, because the test binary defines them itself, and
//! this keeps account of what a stick would hold: a change to a folder is on
//! it for certain once that folder was flushed, and until then may or may not
//! be, each change by itself. From that account come all the states a pull
//! can leave ([`State`]), and any of them can be laid out again as a folder.
//!
//! What FAT does and a Mac's own disk does not is played here too:
//! - Two names a pull left for one file share its place. Removing either
//!   frees it, so the other one reads as rubbish from then on ([`FREED`]).
//! - A folder can stand under two names, and is then the same folder.
//! - What was being made can stay as a name that answers EINVAL to all.
#![allow(unsafe_code, unused_unsafe)]
// `open` and `fcntl` below spell out where arm64 passes a variable argument. Newer Rust checks for the C form.
#![allow(unknown_lints, invalid_runtime_symbol_definitions)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr, CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

/// What a file reads as once its place was freed under it.
pub const FREED: &[u8] = b"freed: anything may stand here by now";

/// Times are fixed, so that equal states are equal, and lie in the order a real sync gives them.
pub const OLD: u64 = 1_600_000_000;
pub const STAGED: u64 = 1_700_000_000;
pub const INTENT: u64 = 1_720_000_000;
pub const LATE: u64 = 1_750_000_000;
const NOW: u64 = 1_760_000_000;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Thing {
    Folder,
    /// The same folder as the one at this path.
    SameFolder(PathBuf),
    File { bytes: Arc<Vec<u8>>, time: u64 },
    /// The same file as the one at this path.
    SameFile(PathBuf),
    /// Only a name; `true` for a folder.
    Scrap(bool),
}

/// All that is on a stick, by path. Parents sort before what they hold.
pub type State = BTreeMap<PathBuf, Thing>;

/// A [`State`] in a file, for a long run made in parts. All that is ever written in one is text.
pub mod saved {
    use super::{Arc, PathBuf, State, Thing};
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    type Row = (PathBuf, char, String, u64);

    pub fn serialize<S: Serializer>(state: &State, to: S) -> Result<S::Ok, S::Error> {
        let row = |(path, thing): (&PathBuf, &Thing)| -> Row {
            let (kind, text, time) = match thing {
                Thing::Folder => ('d', String::new(), 0),
                Thing::SameFolder(real) => ('D', real.to_str().unwrap().to_owned(), 0),
                Thing::File { bytes, time } => ('f', String::from_utf8(bytes.to_vec()).unwrap(), *time),
                Thing::SameFile(real) => ('F', real.to_str().unwrap().to_owned(), 0),
                Thing::Scrap(folder) => ('s', String::new(), u64::from(*folder)),
            };
            (path.clone(), kind, text, time)
        };
        state.iter().map(row).collect::<Vec<_>>().serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<State, D::Error> {
        Ok(Vec::<Row>::deserialize(from)?.into_iter().map(|(path, kind, text, time)| (path, match kind {
            'd' => Thing::Folder,
            'D' => Thing::SameFolder(text.into()),
            'f' => Thing::File { bytes: Arc::new(text.into_bytes()), time },
            'F' => Thing::SameFile(text.into()),
            _ => Thing::Scrap(time == 1),
        })).collect())
    }
}

/// One change of one name in one folder. Files and folders go by inode.
#[derive(Clone, Debug)]
struct Change {
    folder: u64,
    name: OsString,
    to: Option<u64>,
    /// Another name stood for the file that lost this one.
    frees: Option<u64>,
}

/// How to treat what was not flushed itself when its name was kept.
#[derive(Clone, Copy, PartialEq)]
enum Unflushed {
    Whole,
    Empty,
    Scrap,
}

pub struct Stick {
    root: PathBuf,
    /// Folders that are another folder too, and which.
    twins: Vec<(PathBuf, PathBuf)>,
    scraps: BTreeSet<PathBuf>,
    /// The inode of a stand-in, and that of what it stands for.
    stands_for: BTreeMap<u64, u64>,
    /// `true` for a folder.
    scrap_nodes: BTreeMap<u64, bool>,
    flushed: BTreeMap<u64, BTreeMap<OsString, u64>>,
    pending: Vec<Change>,
    files: BTreeMap<u64, (Arc<Vec<u8>>, u64)>,
    whole: BTreeSet<u64>,
    freed: BTreeSet<u64>,
    /// What still fits of kept copies, as [`weight`] counts; `None` for plenty.
    pub room: Option<usize>,
    /// The time a rewritten record gets.
    pub intent: u64,
    pub watch: bool,
    /// The name whose making starts the watch.
    pub watch_from: Option<PathBuf>,
    /// How often new bytes took a place, and where that count stood when a file was freed under its other name.
    written: usize,
    freed_at: BTreeMap<u64, usize>,
    /// Removals that would have freed a place something new had taken.
    pub harm: Vec<String>,
    seen: HashSet<State>,
    pub states: Vec<(State, String)>,
    ops: usize,
    last: String,
}

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static STICK: RefCell<Option<Stick>> = const { RefCell::new(None) };
}

/// Runs `work` with every system call on this thread going to `stick`.
pub fn on<T>(stick: Stick, work: impl FnOnce() -> T) -> (T, Stick) {
    STICK.set(Some(stick));
    ON.set(true);
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    ON.set(false);
    let mut stick = STICK.take().unwrap();
    if stick.watch {
        stick.look();
    }
    match done {
        Ok(done) => (done, stick),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

impl Stick {
    /// Lays `state` out in the empty folder `root`, all of it on the stick.
    pub fn lay_out(root: &Path, state: &State) -> Self {
        let (mut twins, mut scraps) = (Vec::new(), BTreeSet::new());
        for (path, thing) in state {
            let at = root.join(path);
            match thing {
                Thing::Folder => std::fs::create_dir(&at).unwrap(),
                Thing::SameFolder(real) => {
                    std::fs::create_dir(&at).unwrap();
                    twins.push((at, root.join(real)));
                }
                Thing::File { bytes, time } => {
                    std::fs::write(&at, &**bytes).unwrap();
                    set_time(&at, *time);
                }
                Thing::SameFile(real) => std::fs::hard_link(root.join(real), &at).unwrap(),
                Thing::Scrap(folder) => {
                    if *folder { std::fs::create_dir(&at).unwrap() } else { std::fs::write(&at, b"").unwrap() }
                    scraps.insert(at);
                }
            }
        }
        let mut stick = Self {
            root: root.to_owned(), twins, scraps, stands_for: BTreeMap::new(), scrap_nodes: BTreeMap::new(), flushed: BTreeMap::new(),
            pending: Vec::new(), files: BTreeMap::new(), whole: BTreeSet::new(), freed: BTreeSet::new(), room: None, intent: INTENT,
            watch: true, watch_from: None, written: 0, freed_at: BTreeMap::new(), harm: Vec::new(), seen: HashSet::new(), states: Vec::new(), ops: 0, last: "start".into(),
        };
        for (twin, real) in &stick.twins {
            stick.stands_for.insert(node(twin).unwrap(), node(real).unwrap());
        }
        stick.scrap_nodes = stick.scraps.iter().map(|path| (node(path).unwrap(), path.is_dir())).collect();
        stick.scan(&root.to_owned());
        stick
    }

    fn scan(&mut self, folder: &Path) {
        let id = self.id(folder).unwrap();
        self.whole.insert(id);
        let mut names = BTreeMap::new();
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let path = entry.path();
            let id = self.id(&path).unwrap();
            names.insert(entry.file_name(), id);
            if self.scraps.contains(&path) || self.twins.iter().any(|(twin, _)| *twin == path) {
                continue;
            }
            if path.is_dir() { self.scan(&path) } else { self.keep(id, &path) }
        }
        self.flushed.insert(id, names);
    }

    /// The file `id` has its bytes on the stick.
    fn keep(&mut self, id: u64, path: &Path) {
        self.files.insert(id, self.read(path));
        self.whole.insert(id);
    }

    fn read(&self, path: &Path) -> (Arc<Vec<u8>>, u64) {
        let time = std::fs::metadata(path).unwrap().modified().unwrap().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let time = if time < NOW { time } else if path.ends_with("publication.json") { self.intent } else { LATE };
        (Arc::new(std::fs::read(path).unwrap()), time)
    }

    fn id(&self, path: &Path) -> Option<u64> {
        let node = node(path)?;
        Some(*self.stands_for.get(&node).unwrap_or(&node))
    }

    /// Where `path` really is, for a path that leads through a doubled folder. `None` through a scrap.
    fn real(&self, path: &Path) -> Option<PathBuf> {
        let mut path = path.to_owned();
        for (twin, real) in &self.twins {
            if let Ok(rest) = path.strip_prefix(twin) {
                path = if rest.as_os_str().is_empty() { real.clone() } else { real.join(rest) };
            }
        }
        (!path.ancestors().any(|at| self.scraps.contains(at))).then_some(path)
    }

    /// As [`Self::real`], of the name itself and not what it leads to.
    fn real_name(&self, path: &Path) -> Option<PathBuf> {
        if self.scraps.contains(path) { return None; }
        Some(self.real(path.parent()?)?.join(path.file_name()?))
    }

    fn slot(&self, path: &Path) -> (u64, OsString) {
        (self.id(path.parent().unwrap()).unwrap(), path.file_name().unwrap().to_owned())
    }

    fn now(&self, (folder, name): &(u64, OsString)) -> Option<u64> {
        self.pending.iter().rev().find(|change| change.folder == *folder && change.name == *name)
            .map_or_else(|| self.flushed.get(folder).and_then(|names| names.get(name)).copied(), |change| change.to)
    }

    /// Notes a file that was made since the last call.
    fn made(&mut self, path: &Path) {
        let (slot, id) = (self.slot(path), self.id(path));
        if self.now(&slot) != id {
            self.pending.push(Change { folder: slot.0, name: slot.1, to: id, frees: None });
        }
    }

    fn change(&mut self, (folder, name): (u64, OsString), to: Option<u64>, frees: Option<u64>) {
        self.pending.push(Change { folder, name, to, frees });
    }

    /// Frees the place of the file at `path` if another name stands for it too.
    fn free(&mut self, path: &Path) -> Option<u64> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if meta.is_file() && std::fs::read(path).is_ok_and(|bytes| bytes == FREED) && self.written > self.freed_at.get(&meta.ino()).copied().unwrap_or(0) {
            self.harm.push(format!("{} is removed after its place was taken again", path.strip_prefix(&self.root).unwrap_or(path).display()));
        }
        if !meta.is_file() || meta.nlink() < 2 {
            return None;
        }
        self.freed_at.insert(meta.ino(), self.written);
        let (file, time) = (std::fs::File::options().write(true).open(path).unwrap(), meta.modified().unwrap());
        file.set_len(0).unwrap();
        file.write_all_at(FREED, 0).unwrap();
        file.set_modified(time).unwrap();
        Some(meta.ino())
    }

    /// A file that goes leaves its room, once.
    fn gives_room(&mut self, path: &Path) {
        if let (Some(room), Ok(bytes)) = (&mut self.room, std::fs::read(path)) {
            if bytes != FREED { *room += weight(&bytes); }
        }
    }

    /// The file at `path` is about to be written over: it is not whole until it is flushed again.
    fn emptied(&mut self, path: &Path) {
        if let Some(id) = self.real(path).filter(|path| path.is_file()).and_then(|path| self.id(&path)) {
            self.whole.remove(&id);
            self.files.insert(id, (Arc::default(), LATE));
        }
    }

    fn told(&mut self, what: &str, path: &Path) {
        self.ops += 1;
        self.last = format!("{} {what} {}", self.ops, path.strip_prefix(&self.root).unwrap_or(path).display());
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), c_int> {
        let (Some(from), Some(to)) = (self.real_name(from), self.real_name(to)) else { return Err(EINVAL) };
        let Some(id) = self.id(&from) else { return Err(ENOENT) };
        if !to.parent().is_some_and(Path::is_dir) { return Err(ENOENT); }
        if !from.is_dir() { self.made(&from); }
        let mut frees = None;
        if to.symlink_metadata().is_ok() {
            self.gives_room(&to);
            frees = self.free(&to);
            if self.id(&to) == Some(id) {
                std::fs::remove_file(&to).unwrap();
            }
        }
        let (left, taken) = (self.slot(&from), self.slot(&to));
        std::fs::rename(&from, &to).map_err(code)?;
        for (twin, real) in &mut self.twins {
            for path in [twin, real] { moved(path, &from, &to); }
        }
        self.scraps = std::mem::take(&mut self.scraps).into_iter().map(|mut path| { moved(&mut path, &from, &to); path }).collect();
        if to.ends_with("publication.json") { if let Some(file) = self.files.get_mut(&id) { file.1 = self.intent; } }
        self.change(taken, Some(id), frees);
        self.change(left, None, None);
        self.told("rename to", &to);
        self.watch |= self.watch_from.as_ref() == Some(&to);
        Ok(())
    }

    fn unlink(&mut self, path: &Path) -> Result<(), c_int> {
        let Some(path) = self.real_name(path) else { return Err(EINVAL) };
        if path.symlink_metadata().is_err() { return Err(ENOENT); }
        if !path.is_dir() { self.made(&path); }
        self.gives_room(&path);
        let frees = self.free(&path);
        std::fs::remove_file(&path).map_err(code)?;
        let slot = self.slot(&path);
        self.change(slot, None, frees);
        self.told("remove", &path);
        Ok(())
    }

    fn rmdir(&mut self, path: &Path) -> Result<(), c_int> {
        let Some(path) = self.real_name(path) else { return Err(EINVAL) };
        let real = self.real(&path).unwrap();
        if std::fs::read_dir(&real).map_err(code)?.next().is_some() { return Err(ENOTEMPTY); }
        let (slot, id) = (self.slot(&path), self.id(&path).unwrap());
        std::fs::remove_dir(&path).map_err(code)?;
        // The other name of a doubled folder has no place any more.
        for (twin, real) in std::mem::take(&mut self.twins) {
            let other = if twin == path { real } else if real == path { twin } else { self.twins.push((twin, real)); continue };
            self.scraps.insert(other);
            self.scrap_nodes.insert(id, true);
        }
        self.change(slot, None, None);
        self.told("remove folder", &path);
        Ok(())
    }

    fn mkdir(&mut self, path: &Path, make: impl FnOnce(&Path) -> Result<(), c_int>) -> Result<(), c_int> {
        let Some(path) = self.real_name(path) else { return Err(EINVAL) };
        make(&path)?;
        let (slot, id) = (self.slot(&path), self.id(&path));
        self.change(slot, id, None);
        self.told("make folder", &path);
        Ok(())
    }

    /// The bytes of a file, or the names in a folder, are on the stick.
    fn flush(&mut self, path: &Path) {
        if !path.starts_with(&self.root) { return; }
        let Some(id) = self.id(path) else { return };
        let folder = path.is_dir();
        if folder {
            // Its list is written whole, with files that are not flushed themselves yet.
            let files: Vec<_> = std::fs::read_dir(path).into_iter().flatten().flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file())).collect();
            for file in files {
                self.made(&file.path());
                // An empty file is only its name.
                if file.metadata().is_ok_and(|meta| meta.len() == 0) { if let Some(id) = self.id(&file.path()) { self.keep(id, &file.path()); } }
            }
        } else {
            self.made(path);
        }
        if self.watch { self.look(); }
        if folder {
            self.whole.insert(id);
            for change in std::mem::take(&mut self.pending) {
                if change.folder != id {
                    self.pending.push(change);
                    continue;
                }
                let names = self.flushed.entry(id).or_default();
                match change.to {
                    Some(to) => names.insert(change.name, to),
                    None => names.remove(&change.name),
                };
                self.freed.extend(change.frees);
            }
        } else {
            self.keep(id, path);
            if self.files[&id].0.len() > 0 { self.written += 1; }
        }
    }

    /// Adds every state a pull could leave at this moment.
    fn look(&mut self) {
        // Per name, what it can stand for: what is flushed, and after each change since. A file
        // that takes a name over leaves a moment in between when nothing has it.
        let mut slots: BTreeMap<(u64, OsString), Vec<(Option<u64>, Option<u64>)>> = BTreeMap::new();
        for change in &self.pending {
            let key = (change.folder, change.name.clone());
            let before = self.flushed.get(&key.0).and_then(|names| names.get(&key.1)).copied();
            let values = slots.entry(key).or_insert_with(|| vec![(before, None)]);
            if values.last().unwrap().0.is_some() && change.to.is_some() { values.push((None, change.frees)); }
            values.push((change.to, change.frees));
        }
        let sizes: Vec<usize> = slots.values().map(Vec::len).collect();
        let mut picks: Vec<Vec<usize>> = Vec::new();
        if sizes.iter().try_fold(1_usize, |all, size| all.checked_mul(*size)).is_some_and(|all| all <= 81) {
            picks.push(vec![0; sizes.len()]);
            for (at, size) in sizes.iter().enumerate() {
                picks = picks.iter().flat_map(|pick| (0..*size).map(|value| { let mut pick = pick.clone(); pick[at] = value; pick })).collect();
            }
        } else {
            // Too many to take all: one late, one early, and the first or last so many.
            let end = |at: usize| sizes[at] - 1;
            for at in (0..sizes.len()).step_by(sizes.len().div_ceil(8)) {
                picks.push((0..sizes.len()).map(|k| if k == at { 0 } else { end(k) }).collect());
                picks.push((0..sizes.len()).map(|k| if k == at { end(k) } else { 0 }).collect());
                picks.push((0..sizes.len()).map(|k| if k <= at { end(k) } else { 0 }).collect());
                picks.push((0..sizes.len()).map(|k| if k >= at { end(k) } else { 0 }).collect());
            }
        }
        for pick in picks {
            let (mut names, mut freed) = (self.flushed.clone(), self.freed.clone());
            for (((folder, name), values), at) in slots.iter().zip(&pick) {
                let names = names.entry(*folder).or_default();
                match values[*at].0 {
                    Some(id) => names.insert(name.clone(), id),
                    None => names.remove(name),
                };
                freed.extend(values[1..=*at].iter().filter_map(|(_, frees)| *frees));
            }
            for unflushed in [Unflushed::Whole, Unflushed::Empty, Unflushed::Scrap] {
                let mut state = State::new();
                let mut places = BTreeMap::new();
                let any = self.draw(&names, &freed, self.id(&self.root).unwrap(), Path::new(""), unflushed, &mut places, &mut state);
                if self.seen.insert(state.clone()) {
                    self.states.push((state, format!("{} {pick:?} {}", self.last, match unflushed { Unflushed::Whole => "", Unflushed::Empty => "empty", Unflushed::Scrap => "scrap" })));
                }
                if !any { break; }
            }
        }
    }

    /// Draws a folder into `state`; `true` if it met anything not flushed itself.
    #[allow(clippy::too_many_arguments)]
    fn draw(&self, names: &BTreeMap<u64, BTreeMap<OsString, u64>>, freed: &BTreeSet<u64>, folder: u64, at: &Path, unflushed: Unflushed, places: &mut BTreeMap<u64, PathBuf>, state: &mut State) -> bool {
        let mut any = false;
        let mut plain: BTreeMap<OsString, u64> = BTreeMap::new();
        // Names that hold a number or chance are numbered in their order.
        for (name, id) in names.get(&folder).into_iter().flatten() {
            let text = name.to_string_lossy();
            // This one holds a time, by which nothing another program wrote is told from the stick's own here.
            if text.starts_with(".seen-") { plain.insert(".seen-1799999999".into(), *id); continue; }
            let name = [".tmp", ".rbxport-staging-", ".rbxport-publication-also-", ".rbxport-retired-", ".rbxport-damaged-", ".rbxport-lost-", ".parting-", ".theirs-", ".folder-", ".alias-"].iter().find(|start| text.starts_with(**start)).map_or_else(|| name.clone(), |start| {
                (1..).map(|n| OsString::from(format!("{start}{n}"))).find(|name| !plain.contains_key(name)).unwrap()
            });
            plain.insert(name, *id);
        }
        for (name, id) in plain {
            let path = at.join(name);
            let is_file = self.files.contains_key(&id);
            if let Some(folder) = self.scrap_nodes.get(&id) {
                state.insert(path, Thing::Scrap(*folder));
                continue;
            }
            let whole = self.whole.contains(&id);
            any |= !whole;
            if let Some(first) = places.get(&id) {
                state.insert(path, if is_file { Thing::SameFile(first.clone()) } else { Thing::SameFolder(first.clone()) });
                continue;
            }
            places.insert(id, path.clone());
            let folder = !is_file && (whole || self.is_folder(id));
            if !whole && unflushed == Unflushed::Scrap {
                state.insert(path, Thing::Scrap(folder));
            } else if folder {
                state.insert(path.clone(), Thing::Folder);
                if whole || unflushed == Unflushed::Whole {
                    any |= self.draw(names, freed, id, &path, unflushed, places, state);
                }
            } else {
                let (bytes, time) = self.files.get(&id).cloned().unwrap_or_else(|| (Arc::default(), LATE));
                let bytes = if freed.contains(&id) { Arc::new(FREED.to_vec()) } else { bytes };
                state.insert(path, Thing::File { bytes, time });
            }
        }
        any
    }

    /// Made as a folder and not flushed since; files are made by `open`, which is not followed.
    fn is_folder(&self, id: u64) -> bool {
        self.flushed.contains_key(&id) || self.pending.iter().any(|change| change.folder == id) || self.folders().contains(&id)
    }

    fn folders(&self) -> BTreeSet<u64> {
        let (mut found, mut left) = (BTreeSet::new(), vec![self.root.clone()]);
        while let Some(folder) = left.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    found.extend(self.id(&entry.path()));
                    left.push(entry.path());
                }
            }
        }
        found
    }

    /// The stick as it is, everything on it.
    pub fn state(&self) -> State {
        let mut state = State::new();
        let mut stick = Self::again(self);
        stick.scan(&self.root);
        stick.draw(&stick.flushed, &BTreeSet::new(), stick.id(&stick.root).unwrap(), Path::new(""), Unflushed::Whole, &mut BTreeMap::new(), &mut state);
        state
    }

    fn again(&self) -> Self {
        Self {
            root: self.root.clone(), twins: self.twins.clone(), scraps: self.scraps.clone(), stands_for: self.stands_for.clone(), scrap_nodes: self.scrap_nodes.clone(),
            flushed: BTreeMap::new(), pending: Vec::new(), files: BTreeMap::new(), whole: BTreeSet::new(), freed: BTreeSet::new(), room: self.room, intent: self.intent,
            watch: false, watch_from: None, written: 0, freed_at: BTreeMap::new(), harm: Vec::new(), seen: HashSet::new(), states: Vec::new(), ops: 0, last: String::new(),
        }
    }
}

/// How much room `bytes` take: a song is far bigger than anything else.
pub fn weight(bytes: &[u8]) -> usize {
    if bytes.starts_with(b"song") { 1000 } else { bytes.len() }
}

fn node(path: &Path) -> Option<u64> {
    path.symlink_metadata().ok().map(|meta| meta.ino())
}

fn moved(path: &mut PathBuf, from: &Path, to: &Path) {
    if let Ok(rest) = path.strip_prefix(from) {
        *path = if rest.as_os_str().is_empty() { to.to_owned() } else { to.join(rest) };
    }
}

pub fn set_time(path: &Path, time: u64) {
    std::fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(time)).unwrap();
}

fn code(error: std::io::Error) -> c_int {
    error.raw_os_error().unwrap()
}

// ---- The system calls ----

const ENOENT: c_int = 2;
const EINVAL: c_int = 22;
const ENOSPC: c_int = 28;
const ENOTEMPTY: c_int = 66;
const F_GETPATH: c_int = 50;
const F_FULLFSYNC: c_int = 51;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn __error() -> *mut c_int;
}

/// The system's own function behind one defined here.
macro_rules! system {
    ($name:literal, $kind:ty) => {{
        static AT: OnceLock<usize> = OnceLock::new();
        let next = std::ptr::without_provenance_mut(usize::MAX);
        let at = *AT.get_or_init(|| unsafe { dlsym(next, concat!($name, "\0").as_ptr().cast()) } as usize);
        unsafe { std::mem::transmute::<usize, $kind>(at) }
    }};
}

/// Answers with the stick, unless this thread is not on one or the stick itself is asking.
fn ask<T>(answer: impl FnOnce(&mut Stick) -> T) -> Option<T> {
    if !ON.try_with(Cell::get).unwrap_or(false) {
        return None;
    }
    ON.set(false);
    let answer = STICK.with_borrow_mut(|stick| stick.as_mut().map(answer));
    ON.set(true);
    answer
}

fn path<'a>(at: *const c_char) -> &'a Path {
    Path::new(OsStr::from_bytes(unsafe { CStr::from_ptr(at) }.to_bytes()))
}

fn fail(code: c_int) -> c_int {
    unsafe { *__error() = code };
    -1
}

fn ended(result: Result<(), c_int>) -> c_int {
    result.map_or_else(fail, |()| 0)
}

type OnePath = unsafe extern "C" fn(*const c_char) -> c_int;

#[no_mangle]
unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    match ask(|stick| stick.rename(path(from), path(to))) {
        Some(done) => ended(done),
        None => unsafe { system!("rename", unsafe extern "C" fn(*const c_char, *const c_char) -> c_int)(from, to) },
    }
}

#[no_mangle]
unsafe extern "C" fn unlink(at: *const c_char) -> c_int {
    ask(|stick| stick.unlink(path(at))).map_or_else(|| unsafe { system!("unlink", OnePath)(at) }, ended)
}

#[no_mangle]
unsafe extern "C" fn rmdir(at: *const c_char) -> c_int {
    ask(|stick| stick.rmdir(path(at))).map_or_else(|| unsafe { system!("rmdir", OnePath)(at) }, ended)
}

#[no_mangle]
unsafe extern "C" fn mkdir(at: *const c_char, mode: u16) -> c_int {
    let make = system!("mkdir", unsafe extern "C" fn(*const c_char, c_int) -> c_int);
    let done = ask(|stick| stick.mkdir(path(at), |real| {
        let real = CString::new(real.as_os_str().as_bytes()).unwrap();
        if unsafe { make(real.as_ptr(), c_int::from(mode)) } == 0 { Ok(()) } else { Err(unsafe { *__error() }) }
    }));
    done.map_or_else(|| unsafe { make(at, c_int::from(mode)) }, ended)
}

/// `path` as the system finds it: through a doubled folder, or `Err` through a scrap.
fn found(at: *const c_char) -> Option<Result<CString, c_int>> {
    ask(|stick| stick.real(path(at)).map(|real| CString::new(real.as_os_str().as_bytes()).unwrap()).ok_or(EINVAL))
}

/// Runs one call that takes a path first and says -1 (or null) when it fails.
macro_rules! by_path {
    ($at:ident, $failed:expr, |$real:ident| $call:expr) => {
        match found($at) {
            None => { let $real = $at; unsafe { $call } }
            Some(Ok(real)) => { let $real = real.as_ptr(); unsafe { $call } }
            Some(Err(code)) => { fail(code); $failed }
        }
    };
}

type Look = unsafe extern "C" fn(*const c_char, *mut c_void) -> c_int;

#[no_mangle]
unsafe extern "C" fn stat(at: *const c_char, out: *mut c_void) -> c_int {
    by_path!(at, -1, |real| system!("stat", Look)(real, out))
}

#[no_mangle]
unsafe extern "C" fn lstat(at: *const c_char, out: *mut c_void) -> c_int {
    by_path!(at, -1, |real| system!("lstat", Look)(real, out))
}

#[no_mangle]
unsafe extern "C" fn opendir(at: *const c_char) -> *mut c_void {
    by_path!(at, std::ptr::null_mut(), |real| system!("opendir", unsafe extern "C" fn(*const c_char) -> *mut c_void)(real))
}

// `open` and `fcntl` take a last argument that arm64 Macs pass on the stack, after the eight registers.
#[no_mangle]
unsafe extern "C" fn open(at: *const c_char, flags: c_int, _: usize, _: usize, _: usize, _: usize, _: usize, _: usize, mode: c_int) -> c_int {
    const O_TRUNC: c_int = 0x400;
    if flags & O_TRUNC != 0 { ask(|stick| stick.emptied(path(at))); }
    by_path!(at, -1, |real| system!("open", unsafe extern "C" fn(*const c_char, c_int, ...) -> c_int)(real, flags, mode))
}

#[no_mangle]
unsafe extern "C" fn fcntl(file: c_int, what: c_int, _: usize, _: usize, _: usize, _: usize, _: usize, _: usize, with: usize) -> c_int {
    // Every full flush follows a plain one, which was noted.
    if what == F_FULLFSYNC && ON.try_with(Cell::get).unwrap_or(false) {
        return 0;
    }
    unsafe { system!("fcntl", unsafe extern "C" fn(c_int, c_int, ...) -> c_int)(file, what, with) }
}

fn path_of(file: c_int) -> PathBuf {
    let mut buffer = [0_u8; 1024];
    let asked = unsafe { system!("fcntl", unsafe extern "C" fn(c_int, c_int, ...) -> c_int)(file, F_GETPATH, buffer.as_mut_ptr()) };
    assert_eq!(asked, 0);
    path(buffer.as_ptr().cast()).to_owned()
}

#[no_mangle]
unsafe extern "C" fn fsync(file: c_int) -> c_int {
    ask(|stick| stick.flush(&path_of(file))).map_or_else(|| unsafe { system!("fsync", unsafe extern "C" fn(c_int) -> c_int)(file) }, |()| 0)
}

#[no_mangle]
unsafe extern "C" fn write(file: c_int, bytes: *const c_void, count: usize) -> isize {
    // The record is small, and the exporter keeps room for it.
    let kept = |path: &Path| path.iter().any(|part| part == ".previous" || part == ".rejected" || part == ".outgoing" || [".outgoing-", ".spare-"].iter().any(|start| part.to_string_lossy().starts_with(start))) && path.extension().is_none_or(|kind| kind != "json");
    let fits = ask(|stick| {
        let Some(room) = stick.room else { return true };
        let needs = weight(unsafe { std::slice::from_raw_parts(bytes.cast(), count) });
        if !kept(&path_of(file)) { return true; }
        stick.room = room.checked_sub(needs).or(stick.room);
        needs <= room
    });
    if fits == Some(false) {
        return fail(ENOSPC) as isize;
    }
    unsafe { system!("write", unsafe extern "C" fn(c_int, *const c_void, usize) -> isize)(file, bytes, count) }
}
