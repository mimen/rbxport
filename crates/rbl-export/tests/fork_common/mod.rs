//! Small random libraries, random edits between syncs, and what must be true
//! of the stick after each sync and at every step of its switch-over.
//!
//! Each recording is one constant level, so a song can be told by its sound
//! even after a conversion. Each analysis holds one beat and one cue at times
//! no other song has.
#![allow(dead_code, clippy::pedantic, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::print_stderr)]

use rbl_export::{ExportOptions, ExportReport, SourcePlaylist, SourceTrack, SyncNode, SyncSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const JOURNAL: &str = ".rbxport-publication";

/// `SplitMix64`, so a printed seed is all a run needs.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
    pub fn pick<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())].clone()
    }
}

const STEP: i32 = 64;

/// Stereo 16-bit audio at one level: WAV at 44.1 kHz, which players take, or
/// AIFF at 96 kHz, which the compatibility setting converts.
pub fn audio(aiff: bool, recording: u32, frames: usize) -> Vec<u8> {
    let sample = i16::try_from(recording as i32 * STEP).unwrap();
    let len = u32::try_from(frames * 4).unwrap();
    let mut b = Vec::new();
    if aiff {
        b.extend(b"FORM");
        b.extend((len + 46).to_be_bytes());
        b.extend(b"AIFFCOMM");
        b.extend(18_u32.to_be_bytes());
        b.extend(2_u16.to_be_bytes());
        b.extend(u32::try_from(frames).unwrap().to_be_bytes());
        b.extend(16_u16.to_be_bytes());
        b.extend([0x40, 0x0F, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]);
        b.extend(b"SSND");
        b.extend((len + 8).to_be_bytes());
        b.extend([0; 8]);
        (0..frames * 2).for_each(|_| b.extend(sample.to_be_bytes()));
    } else {
        b.extend(b"RIFF");
        b.extend((len + 36).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16_u32.to_le_bytes());
        for word in [1_u16, 2] {
            b.extend(word.to_le_bytes());
        }
        b.extend(44_100_u32.to_le_bytes());
        b.extend(176_400_u32.to_le_bytes());
        for word in [4_u16, 16] {
            b.extend(word.to_le_bytes());
        }
        b.extend(b"data");
        b.extend(len.to_le_bytes());
        (0..frames * 2).for_each(|_| b.extend(sample.to_le_bytes()));
    }
    b
}

/// Which recording these bytes play, from the middle of the sound.
pub fn recording(bytes: &[u8]) -> Result<u32, String> {
    let at = |tag: &[u8; 4]| bytes.windows(4).position(|w| w == tag).ok_or(format!("no {}", String::from_utf8_lossy(tag)));
    let (sound, big, bits) = if bytes.starts_with(b"FORM") {
        (at(b"SSND")? + 16, true, 16)
    } else if bytes.starts_with(b"RIFF") {
        let fmt = at(b"fmt ")? + 8;
        (at(b"data")? + 8, false, usize::from(u16::from_le_bytes([bytes[fmt + 14], bytes[fmt + 15]])))
    } else {
        return Err(format!("not audio, {} bytes", bytes.len()));
    };
    let wide = bits / 8;
    let middle = sound + (bytes.len() - sound) / wide / 4 * 2 * wide;
    let sample = bytes.get(middle..middle + wide).ok_or("cut short")?;
    let (high, low) = if big { (sample[0], sample[1]) } else { (sample[wide - 1], sample[wide - 2]) };
    let level = i32::from(i16::from_be_bytes([high, low]));
    let nearest = (level + STEP / 2) / STEP;
    if (level - nearest * STEP).abs() > 12 {
        return Err(format!("level {level} is no recording's"));
    }
    u32::try_from(nearest).map_err(|e| e.to_string())
}

pub fn analysis(beat: u32) -> [(&'static str, Vec<u8>); 2] {
    let beats = [rbl_anlz::Beat { beat_number: 1, tempo_x100: 12_000, time_ms: beat }];
    ["DAT", "EXT"].map(|ext| (ext, rbl_anlz::AnlzBuilder::new().path("/library.wav").beat_grid(&beats).cue_lists(ext == "EXT").finish()))
}

/// The one beat and the one cue of an analysis file, and the song it says it is for.
pub fn heard(bytes: &[u8]) -> Result<(String, Option<u32>, Option<u32>), String> {
    let parsed = rbl_anlz::parse(bytes).map_err(|e| format!("analysis: {e}"))?;
    let mut cues: Vec<u32> = parsed.cue_entries().iter().chain(&parsed.legacy_cue_entries()).map(|cue| cue.time_ms).collect();
    cues.dedup();
    if cues.len() > 1 {
        return Err(format!("cues of more than one song: {cues:?}"));
    }
    Ok((parsed.path().unwrap_or_default(), parsed.beat_grid().and_then(|grid| grid.first().map(|beat| beat.time_ms)), cues.first().copied()))
}

/// One song as a library on the stick lists it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Row {
    pub title: String,
    pub path: String,
    pub analysis: String,
    pub cover: String,
    pub id: u32,
    pub rating: u8,
}

pub fn legacy(bytes: &[u8]) -> Result<Vec<Row>, String> {
    let pdb = rbl_pdb::Pdb::parse(bytes).map_err(|e| format!("export.pdb: {e}"))?;
    let rows = pdb.table(rbl_pdb::PageType::Tracks).map(|table| pdb.track_rows(table)).unwrap_or_default();
    let covers: BTreeMap<u32, String> = pdb.table(rbl_pdb::PageType::Artwork).map(|table| pdb.named_rows(table).into_iter().map(|row| (row.id, row.name)).collect()).unwrap_or_default();
    Ok(rows.into_iter().map(|t| Row {
        title: t.title, path: t.file_path, analysis: t.analyze_path, id: t.id, rating: t.rating,
        cover: covers.get(&t.artwork_id).cloned().unwrap_or_default(),
    }).collect())
}

/// The rows of `exportLibrary.db`, and each song's cue times there.
pub fn one_library(database: &[u8], log: Option<&[u8]>) -> Result<(Vec<Row>, BTreeMap<u32, Vec<i64>>), String> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("exportLibrary.db");
    std::fs::write(&file, database).unwrap();
    if let Some(log) = log {
        std::fs::write(dir.path().join("exportLibrary.db-wal"), log).unwrap();
    }
    let read = || -> Result<_, Box<dyn std::error::Error>> {
        let db = rbl_onelibrary::ExportLibrary::open_read_only(&file)?;
        let rows = db.connection()
            .prepare("select c.title, c.path, c.analysisDataFilePath, i.path, c.content_id, c.rating from content c left join image i on i.image_id = c.image_id")?
            .query_map([], |r| Ok(Row {
                title: r.get(0)?, path: r.get(1)?, analysis: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                cover: r.get::<_, Option<String>>(3)?.unwrap_or_default(), id: r.get(4)?, rating: r.get::<_, Option<u8>>(5)?.unwrap_or_default(),
            }))?.collect::<Result<Vec<_>, _>>()?;
        let mut cues = BTreeMap::<u32, Vec<i64>>::new();
        for cue in db.connection().prepare("select content_id, inUsec from cue")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (song, at): (u32, i64) = cue?;
            cues.entry(song).or_default().push(at / 1000);
        }
        Ok((rows, cues))
    };
    read().map_err(|e| format!("exportLibrary.db: {e}"))
}

pub type Tree = BTreeMap<String, Vec<u8>>;

pub fn walk(root: &Path, look: &mut dyn FnMut(String, &Path)) {
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            // What macOS puts on a disk of its own.
            if entry.file_name().to_string_lossy().starts_with("._") || [".Trashes", ".fseventsd", ".Spotlight-V100", ".TemporaryItems"].iter().any(|name| entry.file_name() == *name) {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                look(entry.path().strip_prefix(root).unwrap().to_str().unwrap().to_owned(), &entry.path());
            }
        }
    }
}

/// Two spellings that are one name on a Mac's disk are one here. The dotless
/// i has `I` for a capital, and still no disk takes the two for one: not a
/// Mac's, not FAT32 and not exFAT.
fn one_spelling(path: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    path.nfc().collect::<String>().to_lowercase().split('ı').map(str::to_uppercase).collect::<Vec<_>>().join("ı")
}

/// The one name two spellings of a song's file have where the disk takes them
/// for one, as a Mac's does and every stick. `Ann` and `ANN` are one folder
/// there, under the spelling that came first. Linux keeps them apart.
pub fn on_disk(path: &str) -> String {
    static ONE_NAME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let one_name = *ONE_NAME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Ann"), b"").unwrap();
        dir.path().join("ANN").exists()
    });
    match path.find("Contents/").filter(|_| one_name) {
        Some(at) => format!("{}{}", &path[..at + 9], one_spelling(&path[at + 9..])),
        None => path.to_owned(),
    }
}

/// Every file, by its name as [`on_disk`] has it.
pub fn tree(root: &Path) -> Tree {
    let mut files = Tree::new();
    walk(root, &mut |name, path| { files.insert(on_disk(&name), std::fs::read(path).unwrap()); });
    files
}

pub fn times(root: &Path) -> BTreeMap<String, (u64, SystemTime)> {
    let mut files = BTreeMap::new();
    walk(root, &mut |name, path| { let meta = std::fs::metadata(path).unwrap(); files.insert(name, (meta.len(), meta.modified().unwrap())); });
    files
}

pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    walk(from, &mut |name, path| {
        let at = to.join(name);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, std::fs::read(path).unwrap()).unwrap();
        std::fs::File::options().write(true).open(&at).unwrap().set_modified(std::fs::metadata(path).unwrap().modified().unwrap()).unwrap();
    });
}

/// One change of the stick, as the journal has it: the name, whether the new
/// set has a file there, and the name a moved song comes from.
#[derive(Clone, Debug)]
pub struct Change {
    pub path: String,
    pub present: bool,
    pub from: Option<String>,
}

/// The changes a publication makes, in order. For a call while the journal is there.
pub fn changes(stick: &Path) -> Vec<Change> {
    let journal = stick.join(JOURNAL);
    let entries: serde_json::Value = serde_json::from_slice(&std::fs::read(journal.join("publication.json")).unwrap()).unwrap();
    let moves: BTreeMap<String, String> = std::fs::read(journal.join(".moves.json")).ok().map(|b| serde_json::from_slice(&b).unwrap()).unwrap_or_default();
    entries.as_array().unwrap().iter().map(|entry| {
        let path = entry["path"].as_str().unwrap().to_owned();
        Change { from: moves.get(&path).cloned(), present: entry["present"].as_bool().unwrap(), path }
    }).collect()
}

/// Every state a finished switch-over went through, checked as a player would
/// see it: a library that is still the old one finds the old recordings and
/// their own analysis, and one that is new finds the new ones. `stick` is as it
/// is with every change made and the journal still there.
pub fn every_moment(before: &Tree, stick: &Path) -> Result<(), String> {
    let mut changes = changes(stick);
    for change in &mut changes {
        change.path = on_disk(&change.path);
        change.from = change.from.as_deref().map(on_disk);
    }
    let after = tree(stick);
    let root = if after.keys().any(|k| k.starts_with(".PIONEER/")) { ".PIONEER" } else { "PIONEER" };
    let mut now = before.clone();
    // What the publication itself first did to a file, such as folding a log in.
    for change in &changes {
        if let Some(kept) = after.get(&format!("{JOURNAL}/.previous/{}", change.path)) {
            now.insert(change.path.clone(), kept.clone());
        }
    }
    let old = now.clone();
    let [pdb, one] = ["export.pdb", "exportLibrary.db"].map(|name| format!("{root}/rekordbox/{name}"));
    let log = format!("{one}-wal");
    let rows = |tree: &Tree| -> Result<[Vec<Row>; 2], String> {
        Ok([tree.get(&pdb).map_or(Ok(Vec::new()), |b| legacy(b))?, tree.get(&one).map_or(Ok(Vec::new()), |b| Ok::<_, String>(one_library(b, tree.get(&log).map(Vec::as_slice))?.0))?])
    };
    let (old_rows, new_rows) = (rows(&old)?, rows(&after)?);
    let relative = |path: &str| on_disk(path.trim_start_matches('/'));
    let look = |now: &Tree, at: usize, step: &str| -> Result<(), String> {
        for (which, library) in [&pdb, &one].into_iter().enumerate() {
            let is_new = now.get(library) != old.get(library);
            let (songs, home, kind) = if is_new { (&new_rows[which], &after, "new") } else { (&old_rows[which], &old, "old") };
            for song in songs {
                let say = |what: &str| Err(format!("after change {at} of {} ({step}), the {kind} {library} finds {what} for {} at {}", changes.len(), song.title, song.path));
                match (now.get(&relative(&song.path)), home.get(&relative(&song.path))) {
                    (_, None) => {} // It was not there before either.
                    (None, _) => return say("no file"),
                    (Some(here), Some(there)) if here != there => return say("another recording"),
                    _ => {}
                }
                // The same song's newer cover is welcome, another song's is not.
                if let Some(cover) = home.get(&relative(&song.cover)) {
                    let Some(found) = now.get(&relative(&song.cover)) else { return say("no cover") };
                    let same = new_rows[which].iter().any(|row| row.id == song.id && row.title == song.title && row.cover == song.cover);
                    if found != cover && !same {
                        return say("another song's cover");
                    }
                }
                if song.analysis.is_empty() || !home.contains_key(&relative(&song.analysis)) {
                    continue;
                }
                let Some(found) = now.get(&relative(&song.analysis)) else { return say("no analysis") };
                if *found != home[&relative(&song.analysis)] {
                    // The same song's newer cues are welcome.
                    let same = new_rows[which].iter().any(|row| row.id == song.id && row.title == song.title && row.path == song.path && row.analysis == song.analysis);
                    if !same {
                        return say("another song's analysis");
                    }
                }
            }
        }
        Ok(())
    };
    look(&now, 0, "none")?;
    for (at, change) in changes.iter().enumerate() {
        if let Some(from) = &change.from {
            let song = now.remove(from).ok_or(format!("{from} was gone before it moved"))?;
            now.insert(change.path.clone(), song);
        } else if change.present {
            now.insert(change.path.clone(), after.get(&change.path).ok_or(format!("{} did not arrive", change.path))?.clone());
        } else {
            now.remove(&change.path);
        }
        look(&now, at + 1, &change.path)?;
    }
    Ok(())
}

/// Turns a copy of a finished switch-over back into the stick as it was with
/// only the first `done` changes made, and with `half` the next one begun: the
/// previous file is copied aside, and still in its place.
pub fn pull_back(stick: &Path, done: usize, half: bool) {
    let journal = stick.join(JOURNAL);
    let put = |from: &Path, to: &Path| {
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::rename(from, to).unwrap();
    };
    for change in changes(stick).iter().skip(done).rev() {
        let (target, kept) = (stick.join(&change.path), journal.join(".previous").join(&change.path));
        if let Some(from) = &change.from {
            put(&target, &stick.join(from));
            continue;
        }
        if change.present {
            put(&target, &journal.join(&change.path));
        }
        if kept.exists() {
            put(&kept, &target);
        }
    }
    if let Some(next) = changes(stick).get(done).filter(|next| half && next.present && next.from.is_none()) {
        let (target, kept) = (stick.join(&next.path), journal.join(".previous").join(&next.path));
        if target.exists() {
            std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
            std::fs::write(&kept, std::fs::read(&target).unwrap()).unwrap();
            std::fs::File::options().write(true).open(&kept).unwrap().set_modified(std::fs::metadata(&target).unwrap().modified().unwrap()).unwrap();
        }
    }
}

/// A change rekordbox or a player made to `exportLibrary.db` and left in its log.
pub fn write_in_log(stick: &Path, sql: &str) {
    let place = stick.join("PIONEER/rekordbox/exportLibrary.db");
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("exportLibrary.db");
    std::fs::write(&copy, std::fs::read(&place).unwrap()).unwrap();
    let db = rusqlite::Connection::open(&copy).unwrap();
    db.pragma_update(None, "cipher", "sqlcipher").unwrap();
    db.pragma_update(None, "legacy", 4).unwrap();
    db.pragma_update(None, "key", rbl_onelibrary::key::passphrase().unwrap()).unwrap();
    db.pragma_update(None, "journal_mode", "wal").unwrap();
    db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    db.execute_batch(sql).unwrap();
    std::fs::write(&place, std::fs::read(&copy).unwrap()).unwrap();
    std::fs::write(place.with_extension("db-wal"), std::fs::read(copy.with_extension("db-wal")).unwrap()).unwrap();
}

#[derive(Clone, Debug)]
pub struct Song {
    pub id: u64,
    pub folder: PathBuf,
    pub file: String,
    pub artist: String,
    pub album: String,
    pub aiff: bool,
    pub recording: u32,
    pub beat: u32,
    pub cue: u32,
    /// The file is another recording than the analysis was made from.
    pub stale: bool,
    pub cover: Option<u32>,
    pub selected: bool,
    pub away: bool,
    pub rating: u8,
    pub words: String,
    /// What its title says after its number.
    pub called: String,
}

/// A playlist, or a folder of them.
#[derive(Clone, Debug)]
pub struct List {
    pub id: u64,
    pub name: String,
    pub folder: bool,
    pub parent: u64,
    pub songs: Vec<u64>,
}

impl Song {
    pub fn title(&self) -> String {
        format!("Song {} {}", self.id, self.called)
    }
    pub fn source(&self) -> PathBuf {
        self.folder.join(&self.file)
    }
}

/// What the stick should hold of a song.
#[derive(Clone, Debug)]
pub struct Held {
    pub recording: u32,
    pub beat: u32,
    pub cue: u32,
    pub stale: bool,
    pub cover: Option<u32>,
    /// Artist, album, genre, comment and rating.
    pub facts: (String, String, String, String, u8),
}

pub struct World {
    pub rng: Rng,
    pub dir: PathBuf,
    pub songs: Vec<Song>,
    pub lists: Vec<List>,
    pub next: u32,
    pub held: BTreeMap<u64, Held>,
    pub compatibility: Option<rbl_export::CompatibilityFormat>,
    pub own: Tree,
    pub log: Vec<String>,
    /// The names this library's files, artists, albums and playlists have.
    pub files: Vec<String>,
    pub artists: Vec<String>,
    pub albums: Vec<String>,
    pub called: Vec<String>,
}

/// Names real libraries have, in groups whose members come out alike on a
/// stick or nearly so. A library takes its names from a few groups, so its
/// songs still get in each other's way.
pub fn names() -> Vec<Vec<String>> {
    let plain: [&[&str]; 14] = [
        // Capitals, and none at all.
        &["Ann", "ANN", "Zoë", ""],
        &["same", "Same", "other", "Kafé"],
        // What FAT refuses.
        &["AC/DC", "AC_DC", "AC:DC", "ac\\dc"],
        &["What?", "What*", "<What>", "\"What|"],
        // An accent as one character and as two.
        &["Zoe\u{308}", "Zoë", "ZOË", "Zoe"],
        // Windows' own names.
        &["CON", "con.live", "_CON", "Com¹"],
        // Dots and spaces at the ends.
        &["Vol.", "Vol", "Vol . ", " Vol"],
        // Nothing left of it.
        &["...", " ", "Unknown", ".hidden"],
        // Other scripts, some written right to left, and four-byte characters.
        &["山下達郎", "Дима", "אבי", "🎧🔥"],
        &["が", "か\u{3099}", "👩‍🎤", "ไทย"],
        // Letters whose capitals are not one to one.
        &["ΣΑΣ", "σας", "σασ", "Straße"],
        &["İstanbul", "istanbul", "ISTANBUL", "ıstanbul"],
        // Control characters.
        &["Tab\there", "Line\nbreak", "Bell\u{7}", "Tab_here"],
        // What a FAT stick's short names look like, and signs links use.
        &["KAFELA~1", "KAFELANGLANG", "100% #1 & more", "it's 'it'"],
    ];
    let mut groups: Vec<Vec<String>> = plain.iter().map(|group| group.iter().map(|&name| name.to_owned()).collect()).collect();
    // At a folder's 48 characters and a file's 120 bytes, over them only at the end, and the longest a Mac's disk takes.
    let long = |unit: &str, bytes: usize, end: &str| format!("{}{end}", unit.repeat((bytes - end.len()) / unit.len()));
    groups.push(vec![long("a", 48, ""), long("a", 49, "b"), long("a", 49, "c"), long("a", 153, "z")]);
    groups.push(vec![long("a", 116, ""), long("a", 120, "b"), long("a", 121, "c"), long("é", 240, "")]);
    groups.push(vec![long("山", 153, ""), long("山", 153, "x"), long("🔥", 200, ""), long(".", 60, "a")]);
    groups
}

/// Two groups' names together.
fn some_names(rng: &mut Rng) -> Vec<String> {
    let groups = names();
    let mut names = rng.pick(&groups);
    // Most libraries keep to the plain names, so what is edited has plain neighbours.
    names.extend(if rng.one_in(2) { groups[0].clone() } else { rng.pick(&groups) });
    names
}

/// What a library's rows say of a song starts with its number.
pub fn number_of(title: &str) -> u64 {
    title.split(' ').nth(1).and_then(|number| number.parse().ok()).unwrap_or_else(|| panic!("whose title is {title:?}?"))
}

/// Why a stick could not hold a file of this name, if it could not.
pub fn refused_by_fat(path: &str) -> Option<String> {
    path.trim_start_matches('/').split('/').find_map(|part| {
        let stem = part.split('.').next().unwrap_or_default().trim_end().to_uppercase();
        let device = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || stem.strip_prefix("COM").or(stem.strip_prefix("LPT")).is_some_and(|port| port.chars().count() == 1 && "123456789¹²³".contains(port));
        let why = if part.is_empty() { "an empty name" } else if part.ends_with(['.', ' ']) { "a dot or space at the end" }
            else if part.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) || part.chars().any(|c| (c as u32) < 0x20) { "a character FAT refuses" }
            else if part.encode_utf16().count() > 255 { "over 255 characters" } else if device { "a device's name" } else { return None };
        Some(format!("{path:?} has {why}"))
    })
}

const ALBUMS: [&str; 2] = ["Early", "Late"];

impl World {
    pub fn new(seed: u64, dir: &Path) -> Self {
        let mut world = Self { rng: Rng(seed), dir: dir.to_owned(), songs: Vec::new(), lists: Vec::new(), next: 1, held: BTreeMap::new(), compatibility: None, own: Tree::new(), log: Vec::new(), files: Vec::new(), artists: Vec::new(), albums: Vec::new(), called: Vec::new() };
        // A file cannot have these in its name anywhere.
        world.files = some_names(&mut world.rng).into_iter().map(|name| name.replace('/', ":")).collect();
        world.artists = some_names(&mut world.rng);
        world.albums = if world.rng.one_in(2) { ALBUMS.map(str::to_owned).to_vec() } else { some_names(&mut world.rng) };
        world.called = some_names(&mut world.rng);
        for _ in 0..3 + world.rng.below(4) {
            world.add();
        }
        for _ in 0..world.rng.below(4) {
            world.edit_lists();
        }
        world
    }

    fn number(&mut self) -> u32 {
        self.next += 1;
        assert!(self.next < 500, "out of levels");
        self.next
    }

    pub fn write_audio(&mut self, at: usize) {
        let song = &self.songs[at];
        // Few lengths, so another recording often has the very same size.
        let frames = 1500 + 200 * (song.recording as usize % 2);
        std::fs::write(song.source(), audio(song.aiff, song.recording, frames)).unwrap();
    }

    fn write_analysis(&mut self, at: usize) {
        let song = &self.songs[at];
        for (ext, bytes) in analysis(song.beat) {
            std::fs::write(song.folder.join(format!("ANLZ0000.{ext}")), bytes).unwrap();
        }
    }

    fn write_cover(&mut self, at: usize) {
        let song = &self.songs[at];
        for (name, size) in [("artwork.jpg", "l"), ("artwork_s.jpg", "s"), ("artwork_m.jpg", "m")] {
            if let Some(cover) = song.cover {
                std::fs::write(song.folder.join(name), format!("cover {cover} {size}")).unwrap();
            } else {
                let _ = std::fs::remove_file(song.folder.join(name));
            }
        }
    }

    pub fn add(&mut self) {
        let (recording, beat, cue) = (self.number(), self.number(), self.number());
        let id = u64::from(recording);
        let folder = self.dir.join(format!("library/{id}"));
        std::fs::create_dir_all(&folder).unwrap();
        let aiff = self.rng.one_in(3);
        let cover = self.rng.one_in(2).then(|| self.rng.below(4) as u32);
        let file = format!("{}.{}", self.rng.pick(&self.files), if aiff { "aiff" } else { "wav" });
        let song = Song { id, folder, file, artist: self.rng.pick(&self.artists), album: self.rng.pick(&self.albums), aiff, recording, beat, cue, stale: false, cover, selected: true, away: false, rating: 0, words: String::new(), called: self.rng.pick(&self.called) };
        self.log.push(format!("add {id} as {}/{}/{}", song.artist, song.album, song.file));
        self.songs.push(song);
        let at = self.songs.len() - 1;
        self.write_audio(at);
        self.write_analysis(at);
        self.write_cover(at);
    }

    /// One edit a DJ could make between two syncs.
    pub fn edit(&mut self) {
        if self.songs.is_empty() {
            return self.add();
        }
        let (at, other) = (self.rng.below(self.songs.len()), self.rng.below(self.songs.len()));
        let id = self.songs[at].id;
        match self.rng.below(22) {
            0 | 1 => self.add(),
            2 => {
                self.songs[at].selected ^= true;
                self.log.push(format!("{id} selected: {}", self.songs[at].selected));
            }
            3 => {
                let gone = self.songs.remove(at);
                self.log.push(format!("delete {id}"));
                // Imported again from another file of the same name.
                if self.rng.one_in(2) {
                    self.add();
                    let new = self.songs.len() - 1;
                    std::fs::remove_file(self.songs[new].source()).unwrap();
                    let song = &mut self.songs[new];
                    (song.file, song.artist, song.album, song.aiff) = (gone.file, gone.artist, gone.album, gone.aiff);
                    self.log.push(format!("{} takes the names of {id}", self.songs[new].id));
                    self.write_audio(new);
                }
            }
            4 | 5 => {
                (self.songs[at].artist, self.songs[at].album) = (self.rng.pick(&self.artists), self.rng.pick(&self.albums));
                self.log.push(format!("{id} is now {}/{}", self.songs[at].artist, self.songs[at].album));
            }
            6 => {
                let names = (self.songs[other].artist.clone(), self.songs[other].album.clone());
                let mine = std::mem::replace(&mut self.songs[at].artist, names.0);
                self.songs[other].artist = mine;
                self.log.push(format!("{id} and {} swap artists", self.songs[other].id));
            }
            7 | 8 | 9 => {
                self.songs[at].recording = self.number();
                self.songs[at].stale = true;
                self.log.push(format!("{id} is another recording: {}", self.songs[at].recording));
                if !self.songs[at].away {
                    self.write_audio(at);
                }
                if self.rng.one_in(2) {
                    self.songs[at].beat = self.number();
                    self.songs[at].stale = false;
                    self.log.push(format!("{id} is analysed again"));
                    self.write_analysis(at);
                }
            }
            10 if at != other && self.songs[at].aiff == self.songs[other].aiff && !self.songs[at].away && !self.songs[other].away => {
                let mine = self.songs[at].recording;
                self.songs[at].recording = self.songs[other].recording;
                self.songs[other].recording = mine;
                (self.songs[at].stale, self.songs[other].stale) = (true, true);
                let (a, b, between) = (self.songs[at].source(), self.songs[other].source(), self.dir.join("between"));
                std::fs::rename(&a, &between).unwrap();
                std::fs::rename(&b, &a).unwrap();
                std::fs::rename(&between, &b).unwrap();
                self.log.push(format!("{id} and {} swap files", self.songs[other].id));
            }
            11 => {
                self.songs[at].cue = self.number();
                self.log.push(format!("{id} has another cue"));
            }
            12 => {
                self.songs[at].cover = self.rng.one_in(3).then(|| self.rng.below(4) as u32);
                self.log.push(format!("{id} has cover {:?}", self.songs[at].cover));
                self.write_cover(at);
            }
            13 => {
                let (here, there) = (self.songs[at].source(), self.songs[at].folder.join("away"));
                if self.songs[at].away {
                    let _ = std::fs::remove_file(there);
                    self.write_audio(at);
                } else {
                    std::fs::rename(here, there).unwrap();
                }
                self.songs[at].away ^= true;
                self.log.push(format!("{id} is away: {}", self.songs[at].away));
            }
            14 => {
                let old = self.songs[at].source();
                self.songs[at].file = format!("{}.{}", self.rng.pick(&self.files), if self.songs[at].aiff { "aiff" } else { "wav" });
                if !self.songs[at].away && old != self.songs[at].source() {
                    std::fs::rename(old, self.songs[at].source()).unwrap();
                }
                self.log.push(format!("{id} is the file {}", self.songs[at].file));
            }
            16 | 17 | 18 | 19 => self.edit_lists(),
            20 => {
                self.songs[at].rating = self.rng.below(6) as u8;
                self.songs[at].words = self.rng.pick(&self.called);
                self.log.push(format!("{id} is rated {} and called {:?}", self.songs[at].rating, self.songs[at].words));
            }
            _ => {
                self.compatibility = if self.compatibility.is_some() { None } else { Some(rbl_export::CompatibilityFormat::Wav) };
                self.log.push(format!("compatibility {:?}", self.compatibility));
            }
        }
    }

    fn edit_lists(&mut self) {
        let folders: Vec<u64> = std::iter::once(0).chain(self.lists.iter().filter(|list| list.folder).map(|list| list.id)).collect();
        let of = self.rng.below(self.lists.len() + 1);
        let some = |rng: &mut Rng, songs: &[Song]| { let mut some = Vec::new(); for song in songs { if rng.one_in(2) { some.insert(rng.below(some.len() + 1), song.id); } } some };
        if of == self.lists.len() || self.rng.one_in(4) {
            let id = u64::from(self.number()) + 1000;
            let folder = self.rng.one_in(4);
            let songs = if folder { Vec::new() } else { some(&mut self.rng, &self.songs) };
            let name = if folder { format!("Folder {id} {}", self.rng.pick(&self.called)) } else { self.rng.pick(&self.called) };
            let list = List { id, name, folder, parent: self.rng.pick(&folders), songs };
            self.log.push(format!("new {list:?}"));
            self.lists.push(list);
            return;
        }
        match self.rng.below(5) {
            0 => {
                let gone = self.lists.remove(of).id;
                // What was in a deleted folder goes with it.
                let mut gone = vec![gone];
                while let Some(at) = self.lists.iter().position(|list| gone.contains(&list.parent)) {
                    gone.push(self.lists.remove(at).id);
                }
                self.log.push(format!("delete lists {gone:?}"));
            }
            1 => {
                self.lists[of].name = if self.lists[of].folder { format!("{}+", self.lists[of].name) } else { self.rng.pick(&self.called) };
                self.log.push(format!("list {} is called {}", self.lists[of].id, self.lists[of].name));
            }
            2 if !self.lists[of].folder => {
                self.lists[of].parent = self.rng.pick(&folders);
                self.log.push(format!("list {} is in {}", self.lists[of].id, self.lists[of].parent));
            }
            3 => {
                // Folders stay before what is in them.
                let to = self.rng.below(self.lists.len());
                if !self.lists[of].folder && !self.lists[to].folder {
                    self.lists.swap(of, to);
                    self.log.push(format!("lists {} and {} swap places", self.lists[of].id, self.lists[to].id));
                }
            }
            _ if !self.lists[of].folder => {
                self.lists[of].songs = some(&mut self.rng, &self.songs);
                self.log.push(format!("list {} has {:?}", self.lists[of].id, self.lists[of].songs));
            }
            _ => {}
        }
    }

    /// The playlists as the exporter gets them: the one with every song, then the DJ's.
    pub fn playlists(&self) -> Vec<SourcePlaylist> {
        let here: Vec<u64> = self.songs.iter().filter(|song| song.selected).map(|song| song.id).collect();
        let place = |id: &u64| here.iter().position(|song| song == id);
        let mut lists = vec![SourcePlaylist { id: 10, name: "Set".into(), track_indices: (0..here.len()).collect(), ..Default::default() }];
        lists.extend(self.lists.iter().map(|list| SourcePlaylist {
            id: list.id, name: list.name.clone(), parent_id: list.parent, folder: list.folder,
            track_indices: list.songs.iter().filter_map(place).collect(), ..Default::default()
        }));
        lists
    }

    fn title(&self, id: u64) -> String {
        self.songs.iter().find(|song| song.id == id).map_or(format!("no song {id}"), Song::title)
    }

    /// The playlists of both libraries, as a player would walk them.
    fn check_lists(&self, stick: &Path) -> Result<(), String> {
        use rbl_export::device_library::{read, Format};
        let title = |id: &u64| self.title(*id);
        let mut want: Vec<(String, bool, String, Vec<String>)> = Vec::new();
        let name = |id: u64| self.lists.iter().find(|list| list.id == id).map(|list| list.name.clone()).unwrap_or_default();
        want.push(("Set".into(), false, String::new(), self.songs.iter().map(|song| song.id).filter(|id| self.held.contains_key(id)).map(|id| title(&id)).collect()));
        want.extend(self.lists.iter().map(|list| (list.name.clone(), list.folder, name(list.parent), list.songs.iter().filter(|id| self.held.contains_key(id)).map(title).collect())));
        // In each folder in its own order, and the folders in any.
        want.sort_by_key(|list| list.2.clone());
        for format in [Format::DeviceLibrary, Format::OneLibrary] {
            let library = read(stick, format).map_err(|e| format!("{format:?}: {e}"))?;
            let mut nodes: Vec<_> = library.nodes.iter().collect();
            nodes.sort_by_key(|node| node.sequence);
            let mut has: Vec<_> = nodes.into_iter().map(|node| (
                node.name.clone(), node.folder, library.node(node.parent).map(|node| node.name.clone()).unwrap_or_default(),
                node.tracks.iter().map(|id| library.track(*id).map_or(format!("no song {id}"), |song| song.title.clone())).collect::<Vec<_>>(),
            )).collect();
            has.sort_by_key(|list| list.2.clone());
            if has != want {
                return Err(format!("{format:?} has the playlists {has:?}, not {want:?}"));
            }
            for song in &library.tracks {
                let held = &self.held[&number_of(&song.title)];
                let facts = (song.artist.clone(), song.album.clone(), song.genre.clone(), song.comment.clone(), song.rating);
                if facts != held.facts {
                    return Err(format!("{format:?} says {facts:?} of {}, not {:?}", song.title, held.facts));
                }
            }
        }
        Ok(())
    }

    pub fn tracks(&self) -> Vec<SourceTrack> {
        self.songs.iter().filter(|song| song.selected).map(|song| SourceTrack {
            id: song.id,
            source_path: song.source(),
            title: song.title(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            genre: song.words.clone(),
            comment: song.words.clone(),
            rating: song.rating,
            sample_rate: if song.aiff { 96_000 } else { 44_100 },
            duration_sec: 1,
            analysis_source: Some(song.folder.join("ANLZ0000.DAT")),
            artwork: song.cover.map(|_| song.folder.join("artwork.jpg")),
            cues: Some(vec![rbl_anlz::cues::ExportCue { kind: 0, time_ms: song.cue, ..serde_json::from_str(r#"{"kind":0,"time_ms":0,"loop_time_ms":null,"color_id":0,"color_code":0,"comment":"","active_loop":false,"loop_numerator":0,"loop_denominator":0}"#).unwrap() }]),
            metadata: rbl_core::ExportMetadata { bit_depth: 16, ..Default::default() },
            ..Default::default()
        }).collect()
    }

    /// Notes what a sync that went well leaves on the stick.
    pub fn synced(&mut self) {
        let was = std::mem::take(&mut self.held);
        for song in self.songs.iter().filter(|song| song.selected) {
            let now = Held { recording: song.recording, beat: song.beat, cue: song.cue, stale: song.stale, cover: song.cover, facts: (song.artist.clone(), song.album.clone(), song.words.clone(), song.words.clone(), song.rating) };
            let held = if song.away { was.get(&song.id).cloned() } else { Some(now) };
            if let Some(held) = held {
                self.held.insert(song.id, held);
            }
        }
    }

    /// Reads both libraries and every song back.
    pub fn check(&self, stick: &Path) -> Result<(), String> {
        let files = tree(stick);
        // Opened by the name the libraries have, as a player does it.
        let of = |path: &str| std::fs::read(stick.join(path.trim_start_matches('/'))).ok();
        let old = legacy(&of("PIONEER/rekordbox/export.pdb").ok_or("no export.pdb")?)?;
        let (new, cues) = one_library(&of("PIONEER/rekordbox/exportLibrary.db").ok_or("no exportLibrary.db")?, of("PIONEER/rekordbox/exportLibrary.db-wal").as_deref())?;
        let sorted = |rows: &[Row]| { let mut rows = rows.to_vec(); rows.sort(); rows };
        if sorted(&old) != sorted(&new) {
            return Err(format!("the libraries differ: {old:#?} and {new:#?}"));
        }
        let titles: BTreeSet<_> = new.iter().map(|row| row.title.clone()).collect();
        let want: BTreeSet<_> = self.held.keys().map(|id| self.title(*id)).collect();
        if titles != want || new.len() != want.len() {
            return Err(format!("the stick lists {titles:?}, not {want:?}"));
        }
        self.check_lists(stick)?;
        let mut named = BTreeSet::new();
        for row in &new {
            let id = number_of(&row.title);
            let held = &self.held[&id];
            let sound = of(&row.path).ok_or(format!("{} has no file at {}", row.title, row.path))?;
            let plays = recording(&sound).map_err(|e| format!("{}: {e}", row.title))?;
            if plays != held.recording {
                return Err(format!("{} plays recording {plays}, not {}", row.title, held.recording));
            }
            if let Some(why) = refused_by_fat(&row.path) {
                return Err(why);
            }
            if !named.insert(one_spelling(&row.path)) {
                return Err(format!("two songs share {}", row.path));
            }
            if row.analysis.is_empty() {
                if !held.stale {
                    return Err(format!("{} has no analysis", row.title));
                }
            } else {
                for ext in ["DAT", "EXT"] {
                    let path = row.analysis.replace(".DAT", &format!(".{ext}"));
                    let (made_for, beat, cue) = heard(&of(&path).ok_or(format!("{} has no {ext}", row.title))?)?;
                    if made_for != row.path || beat != Some(held.beat) || cue != Some(held.cue) {
                        return Err(format!("{} at {} has the {ext} of {made_for}, beat {beat:?} and cue {cue:?}, not {held:?}", row.title, row.path));
                    }
                }
                if cues.get(&row.id).is_some_and(|cues| cues != &[i64::from(held.cue)]) {
                    return Err(format!("{} has cues {:?} in the library, not {}", row.title, cues.get(&row.id), held.cue));
                }
            }
            let picture = if row.cover.is_empty() { None } else { Some(String::from_utf8_lossy(&of(&row.cover).ok_or(format!("{} has no cover at {}", row.title, row.cover))?).into_owned()) };
            if picture != held.cover.map(|cover| format!("cover {cover} s")) {
                return Err(format!("{} shows {picture:?}, not cover {:?}", row.title, held.cover));
            }
        }
        for (path, bytes) in &self.own {
            if files.get(path) != Some(bytes) {
                return Err(format!("the DJ's own {path} is not as it was"));
            }
        }
        let known: BTreeSet<_> = new.iter().flat_map(|row| [row.path.clone(), row.analysis.clone(), row.analysis.replace(".DAT", ".EXT")]).map(|path| on_disk(path.trim_start_matches('/'))).collect();
        for path in files.keys() {
            let ours = path.starts_with("Contents/") || path.contains("/USBANLZ/");
            // The writers' lock file stays on every stick.
            let scratch = path.starts_with(".rbxport-") && !path.starts_with(".rbxport-write");
            if ours && !known.contains(path) && !self.own.contains_key(path) || scratch {
                let of = heard(&files[path]).map(|(song, ..)| format!(", made for {song}")).unwrap_or_default();
                let listed: Vec<_> = new.iter().map(|row| (&row.title, &row.path, &row.analysis)).collect();
                return Err(format!("{path} is left over{of}. Listed: {listed:?}"));
            }
        }
        Ok(())
    }
}

/// A sync of these tracks into these playlists.
pub fn sync(stick: &Path, tracks: &[SourceTrack], lists: &[SourcePlaylist], compatibility: Option<rbl_export::CompatibilityFormat>, cache: &rbl_export::cache::PreparationCache, progress: &mut dyn FnMut(&str)) -> rbl_export::Result<ExportReport> {
    let tree = lists.iter().map(|list| SyncNode { id: list.id, parent: list.parent_id, attribute: u8::from(list.folder) }).collect();
    let source = SyncSource { db_id: 123, tree, automatic: false, cloud_db_id: 0 };
    let options = ExportOptions { sync: Some(&source), compatibility, cache: Some(cache), ..Default::default() };
    rbl_export::export_with_options(stick, tracks, lists, &[], &options, &mut |p| progress(p.stage))
}

/// Another Mac that syncs from this library, as `src-tauri/src/fork/fetch.rs`
/// does it: a file not here yet is a placeholder nobody may open, and the
/// exporter's asking brings it.
pub struct Client {
    pub cache: PathBuf,
    fresh: std::sync::Arc<std::sync::Mutex<BTreeMap<PathBuf, rbl_export::incremental::FileRevision>>>,
    pub fetched: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
    /// Tells the exporter what the host's own look at each song found.
    pub probes: bool,
}

impl Client {
    pub fn new(cache: &Path) -> Self {
        Self { cache: cache.to_owned(), fresh: Default::default(), fetched: Default::default(), probes: true }
    }

    pub fn here(&self, host: &Path) -> PathBuf {
        self.cache.join(host.strip_prefix("/").unwrap())
    }

    /// The tracks with this Mac's paths, every file of theirs registered.
    pub fn tracks(&self, tracks: &[SourceTrack]) -> Vec<SourceTrack> {
        use std::os::unix::fs::PermissionsExt as _;
        let (fresh, fetched) = (self.fresh.clone(), self.fetched.clone());
        let host = self.cache.clone();
        let fetch: rbl_export::fork_sources::Fetch = std::sync::Arc::new(move |local: &Path| {
            let name = Path::new("/").join(local.strip_prefix(&host).unwrap());
            let revision = rbl_export::incremental::revision_fresh(&name)?.ok_or(std::io::ErrorKind::NotFound)?;
            if fresh.lock().unwrap().get(local) == Some(&revision) {
                return Ok(());
            }
            let part = local.with_extension("part");
            std::fs::write(&part, std::fs::read(&name)?)?;
            std::fs::File::options().write(true).open(&part)?.set_modified(std::fs::metadata(&name)?.modified()?)?;
            std::fs::rename(&part, local)?;
            fresh.lock().unwrap().insert(local.to_owned(), revision);
            fetched.lock().unwrap().push(name);
            Ok(())
        });
        tracks.iter().cloned().map(|mut track| {
            let mut files = vec![track.source_path.clone()];
            files.extend(track.analysis_source.iter().flat_map(|dat| ["DAT", "EXT", "2EX"].map(|ext| dat.with_extension(ext))));
            files.extend(track.artwork.iter().flat_map(|image| ["artwork.jpg", "artwork_s.jpg", "artwork_m.jpg"].map(|name| image.with_file_name(name))));
            for (at, name) in files.into_iter().enumerate() {
                let local = self.here(&name);
                let Some(revision) = rbl_export::incremental::revision_fresh(&name).unwrap() else {
                    let _ = std::fs::remove_file(&local);
                    self.fresh.lock().unwrap().remove(&local);
                    rbl_export::fork_sources::missing(local, name);
                    continue;
                };
                if self.fresh.lock().unwrap().get(&local) != Some(&revision) {
                    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
                    let _ = std::fs::remove_file(&local);
                    let file = std::fs::File::create(&local).unwrap();
                    file.set_len(revision.size).unwrap();
                    file.set_modified(std::fs::metadata(&name).unwrap().modified().unwrap()).unwrap();
                    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o000)).unwrap();
                }
                let probe = (at == 0 && self.probes).then(|| rbl_audio::compatibility::inspect(&name).ok()).flatten();
                rbl_export::fork_sources::register(local, name, revision, probe, fetch.clone());
            }
            track.source_path = self.here(&track.source_path);
            track.analysis_source = track.analysis_source.as_deref().map(|path| self.here(path));
            track.artwork = track.artwork.as_deref().map(|path| self.here(path));
            track
        }).collect()
    }
}
