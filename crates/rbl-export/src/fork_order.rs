//! The order a publication changes a stick in, so that one pulled part-way
//! still plays. Upstream publishes in path order, where `Contents/` comes
//! before `PIONEER/`: the songs a sync removes were gone while the stick's
//! libraries still listed them.
//!
//! New files go first, which no library names yet. Then changed files, then
//! the libraries, and what only the previous libraries named goes last. A
//! rollback walks the same list backwards.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rbl_core::durable::Publication;
use rbl_core::fork_room::{self, Change, Room};

use crate::prepared_audio::{AudioPreparation, ReadyAudio};
use crate::{fork_sources, incremental, Manifest, ManifestTrack, SourceTrack};

/// The player libraries, in the order they switch over. Each one's `-wal` and
/// `-shm` leave just before it: `SQLite` would replay an old log into a new
/// database found beside it (upstream #1399).
const LIBRARIES: [&str; 4] = ["exportLibrary.db", "exportSyncCore.db", "exportExt.pdb", "export.pdb"];

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    /// Nothing on the stick has this name yet.
    New,
    /// Replaces a file both generations name, such as analysis with new cues.
    Changed,
    /// Takes its audio from another name, which the previous libraries use.
    Moved,
    /// A library by its place in `LIBRARIES`, its companions first.
    Library(usize, bool),
    Record,
    Removed,
}

fn step(path: &Path, staged: bool, moved: bool, on_stick: bool) -> Step {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let library = path.parent().and_then(Path::file_name).is_some_and(|dir| dir == "rekordbox")
        .then(|| LIBRARIES.iter().position(|library| name.starts_with(library)))
        .flatten();
    match library {
        Some(at) => Step::Library(at, name == LIBRARIES[at]),
        None if path.ends_with("rbxport/manifest.json") => Step::Record,
        None if moved => Step::Moved,
        None if !staged => Step::Removed,
        None if on_stick => Step::Changed,
        None => Step::New,
    }
}

/// Sorts `files` into publication order. `stage` holds the new images, and
/// `moved` the destinations that take their audio from another name.
pub(crate) fn sort(files: &mut Vec<PathBuf>, destination: &Path, stage: &Path, moved: &BTreeSet<PathBuf>) {
    files.sort_by_cached_key(|path| {
        (step(path, stage.join(path).exists(), moved.contains(path), destination.join(path).exists()), path.clone())
    });
    files.dedup();
}

/// Makes the folder for cues when no published file brings it, since every
/// export leaves one. Else it comes with its files, and on a blank stick all
/// cues arrive in one step (`fork_keep::new_folder`).
pub(crate) fn cue_folder(publication: &Publication, files: &[PathBuf], root_name: &str) -> std::io::Result<()> {
    let folder = Path::new(root_name).join("USBANLZ");
    let companion = |path: &Path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("._"));
    if files.iter().any(|path| path.starts_with(&folder) && !companion(path)) {
        return Ok(());
    }
    publication.make_folders(&[&folder])
}

/// Makes the folders in the stage that the stick doesn't have yet, before the first file is staged. Each has to be made on
/// the stick first (`rbl_core`'s `fork_keep/beside.rs`), and here all of them take one short moment. What is not known yet
/// is made when it is needed: a further folder of covers, or cues for a song whose folder is gone from the stick.
pub(crate) fn new_folders(
    publication: &Publication, root_name: &str, tracks: &[SourceTrack],
    audio: &[crate::Result<AudioPreparation<ReadyAudio>>], previous: Option<&Manifest>, cancelled: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    let known: BTreeSet<&str> = previous.into_iter().flat_map(|manifest| &manifest.tracks).map(|old| old.anlz_dir.as_str()).collect();
    let ready = || tracks.iter().zip(audio).filter_map(|(track, audio)| if let Ok(AudioPreparation::Ready(audio)) = audio { Some((track, audio)) } else { None });
    let songs = ready().filter(|(_, audio)| audio.writes_audio()).filter_map(|(_, audio)| Path::new(&audio.placement.place.audio).parent());
    // The app names the files of an analysis, and they are read later.
    let analysed = |track: &SourceTrack| !track.analysis.is_empty() || track.analysis_source.as_ref().is_some_and(|base| base.is_file());
    let cues = ready().map(|(track, audio)| (track, audio.placement.place.anlz_dir.as_str())).filter(|(track, folder)| !known.contains(folder) && analysed(track)).map(|(_, folder)| Path::new(folder));
    let covers = tracks.iter().any(|track| track.artwork.is_some()).then_some("Artwork");
    let root = Path::new(root_name);
    publication.stage_folders_unless(songs.chain(cues).map(on_stick).chain(covers.into_iter().chain(["rbxport"]).map(|name| root.join(name))), cancelled)
}

/// As [`new_folders`], for the files of one cover.
pub(crate) fn cover_folders(publication: &Publication, files: &[(String, PathBuf)]) -> std::io::Result<()> {
    publication.stage_folders(files.iter().filter_map(|(name, _)| on_stick(Path::new(name)).parent().map(Path::to_owned)))
}

/// As [`new_folders`], for the XDJ-R1's own files. They are always in `PIONEER`. A song that it can't play gets none
/// (`r1::stage`), which is asked only where a folder would be new.
pub(crate) fn new_r1_folders(publication: &Publication, tracks: &[crate::OneLibraryTrack], cancelled: &dyn Fn() -> bool) -> std::io::Result<()> {
    let places = [publication.stage(), publication.stage().parent().unwrap_or(Path::new("."))];
    let plays = |track: &crate::OneLibraryTrack| {
        let audio = on_stick(Path::new(&track.audio_path));
        // One that is still under its old name isn't found, and one that doesn't read ends the sync later.
        places.iter().map(|place| place.join(&audio)).find(|file| file.is_file()).is_none_or(|file| !matches!(rbl_audio::legacy::inspect(&file, cancelled), Ok(None)))
    };
    let new = |folder: &Path| !places.iter().any(|place| place.join(folder).is_dir());
    let folders = tracks.iter().flat_map(|track| {
        let cover = (track.image_id != 0).then(|| crate::artwork_path(track.image_id, "a", false));
        let folders = [Some(on_stick(Path::new(&crate::analysis_directory(&track.audio_path, "PIONEER")))), cover.and_then(|cover| Path::new(&cover).parent().map(on_stick))];
        let new: Vec<PathBuf> = folders.into_iter().flatten().filter(|folder| new(folder)).collect();
        if new.is_empty() || plays(track) { new } else { Vec::new() }
    });
    publication.stage_folders_unless(folders.chain([PathBuf::from("PIONEER/DBH")]), cancelled)
}

/// A path of the libraries, from the top of the stick.
fn on_stick(path: &Path) -> PathBuf {
    path.strip_prefix("/").unwrap_or(path).to_owned()
}

/// The old names of songs that only change their name. Removing them in this
/// publication makes upstream copy each song to its new name instead of
/// renaming it, so the old libraries can still play it until they are
/// replaced. As many as the stick has room for: see [`that_fit`].
///
/// `files` is what else is published. A name one of those takes is left out:
/// upstream copies that song itself, and reports it as copied.
pub(crate) fn old_names(destination: &Path, stage: &Path, files: &[PathBuf], moves: &[(PathBuf, PathBuf)]) -> std::io::Result<Vec<PathBuf>> {
    if moves.is_empty() { return Ok(Vec::new()); }
    let published = rbl_core::durable::RelocationPaths::new(files)?;
    let (mut copied, mut songs) = (Vec::new(), Vec::new());
    for (from, to) in moves {
        let Ok(meta) = std::fs::metadata(destination.join(from)) else { continue };
        let song = Renamed { from, to, size: meta.len() };
        if published.overlaps(destination, Some(stage), from)? {
            copied.push(song);
        } else if crate::path_key(&from.to_string_lossy()) != crate::path_key(&to.to_string_lossy()) {
            // One file under two spellings has only one name to keep.
            songs.push(song);
        }
    }
    let changes: Vec<Change<'_>> = files.iter().map(|path| Change { path, staged: stage.join(path).exists(), there: destination.join(path).exists() }).collect();
    let Ok(room) = Room::on(destination) else { return Ok(Vec::new()) };
    let rest = fork_room::to_keep(room, destination, &changes) + fork_room::to_finish(room, destination, stage, &changes);
    Ok(that_fit(room, stage, rest, &copied, songs))
}

/// A song that goes from one name to another.
struct Renamed<'a> {
    from: &'a Path,
    to: &'a Path,
    size: u64,
}

/// Which of `songs` can keep their old name in `room`: the smallest, for no
/// other choice covers as many. A second copy leaves 64 MB free, and all that
/// the publication still writes: the songs upstream has `copied`, and `rest`.
fn that_fit(room: Room, stage: &Path, rest: u64, copied: &[Renamed<'_>], mut songs: Vec<Renamed<'_>>) -> Vec<PathBuf> {
    const SPARE: u64 = 64 * 1024 * 1024;
    let mut made = BTreeSet::new();
    // The new name's folders are made in the stage, and the old one's among the previous files.
    let mut takes = |song: &Renamed<'_>| {
        let new = fork_room::missing(stage, song.to).into_iter().map(|folder| (true, folder.to_owned()));
        let old = song.from.ancestors().skip(1).map(|folder| (false, folder.to_owned()));
        let folders = new.chain(old).filter(|folder| made.insert(folder.clone())).count() as u64;
        room.file(song.size) + folders * room.folder()
    };
    // By what the songs themselves take, and by all that goes with it.
    let (mut spare, mut whole) = (room, room);
    let upstreams: u64 = copied.iter().map(&mut takes).sum();
    if !spare.take(SPARE + copied.iter().map(|song| song.size).sum::<u64>()) || !whole.take(rest + upstreams) { return Vec::new(); }
    songs.sort_by_key(|song| (song.size, song.from));
    songs.iter().take_while(|song| spare.take(song.size) && whole.take(takes(song))).map(|song| song.from.to_owned()).collect()
}

/// What publication copied, less the songs that only changed their name: for
/// the report they moved, as upstream counts them.
pub(crate) fn still_moved(destination: &Path, kept_names: &[PathBuf], (count, bytes): (usize, u64)) -> (usize, u64) {
    let kept: u64 = kept_names.iter().filter_map(|from| std::fs::metadata(destination.join(from)).ok()).map(|meta| meta.len()).sum();
    (count.saturating_sub(kept_names.len()), bytes.saturating_sub(kept))
}

/// Whether a look at an interrupted sync met a file the stick was pulled while
/// making. Its name is there with nothing behind it, and macOS 15 answers
/// EINVAL to anything asked of it, even to delete it. It lies in the journal and
/// says nothing about the library, so it must not stop recovery, or the stick
/// could never be synced again. An export checks the tags once more after it.
pub(crate) fn is_scrap(error: &crate::ExportError) -> bool {
    matches!(error, crate::ExportError::Io(error) if error.kind() == std::io::ErrorKind::InvalidInput && error.raw_os_error().is_some())
}

/// Folds a database's log into it, in one rename, just before the first change.
/// The log leaves before the database is replaced, and what rekordbox or a
/// player had only written there would be gone if the stick were pulled in
/// between. The log replays the same pages while it is still there. When this
/// cannot be done the publication goes on as upstream's would.
pub(crate) fn settle(database: &Path) {
    let log = database.with_extension("db-wal");
    if !std::fs::metadata(&log).is_ok_and(|meta| meta.len() > 0) {
        return;
    }
    let settled = (|| -> crate::Result<()> {
        let private = tempfile::tempdir()?;
        let copy = private.path().join("library.db");
        std::fs::copy(database, &copy)?;
        std::fs::copy(&log, copy.with_extension("db-wal"))?;
        rbl_onelibrary::playlists::checkpoint_copy(&copy).map_err(std::io::Error::other)?;
        rbl_core::durable::write(database, &std::fs::read(&copy)?)?;
        Ok(())
    })();
    if let Err(error) = settled {
        tracing::warn!(%error, "could not fold the stick's database log into its database");
    }
}

/// The names and analysis folders the stick's songs have before a sync. The old
/// libraries go on naming them until they are replaced, so no other song may
/// take one in the same sync, also when the song that had it leaves it or the
/// stick altogether. A song whose source is another recording by now may not
/// have its own again either: the new recording goes to a new name.
pub(crate) struct Held {
    songs: BTreeMap<String, Song>,
}

struct Song {
    name: String,
    folder: String,
    /// This guard took the folder, not upstream's own for songs that stay.
    folder_is_ours: bool,
    replaced: bool,
}

impl Held {
    /// `names` and `folders` are upstream's reservations, which this adds to.
    pub(crate) fn new(tracks: &[SourceTrack], previous: Option<&Manifest>, unchanged: &BTreeSet<String>, names: &mut BTreeMap<String, usize>, folders: &mut BTreeSet<String>) -> Self {
        let replaced = replaced(tracks, previous, unchanged);
        let songs = previous.into_iter().flat_map(|manifest| &manifest.tracks).filter(|old| !old.in_place && !old.audio.is_empty()).map(|old| {
            let (name, folder) = (crate::audio_reservation_key(&old.audio), crate::analysis_slot_key(&old.anlz_dir, crate::ANLZ_NAME));
            *names.entry(name.clone()).or_default() += 1;
            let folder_is_ours = folders.insert(folder.clone());
            (old.key(), Song { name, folder, folder_is_ours, replaced: replaced.contains(&old.key()) })
        }).collect();
        Self { songs }
    }

    /// Lets a song have its own name and folder while it is being placed.
    /// Returns the claims on the name, for [`Held::hold_again`].
    pub(crate) fn release(&self, old: Option<&ManifestTrack>, names: &mut BTreeMap<String, usize>, folders: &mut BTreeSet<String>) -> usize {
        let Some(song) = old.and_then(|old| self.songs.get(&old.key())) else { return 0 };
        if song.replaced {
            folders.insert(song.folder.clone());
            return 0;
        }
        if song.folder_is_ours {
            folders.remove(&song.folder);
        }
        names.remove(&song.name).unwrap_or_default()
    }

    /// Whether it stayed or went, nobody after it may have them.
    pub(crate) fn hold_again(&self, old: Option<&ManifestTrack>, claims: usize, names: &mut BTreeMap<String, usize>, folders: &mut BTreeSet<String>) {
        if let Some(song) = old.and_then(|old| self.songs.get(&old.key())) {
            *names.entry(song.name.clone()).or_default() += claims;
            folders.insert(song.folder.clone());
        }
    }
}

/// exFAT takes `Νικος` and `Νικοσ` for one folder, and macOS 26 does so on the
/// disk only: a file made through one spelling is not there under the other.
/// A sync that wrote songs of both stopped before it changed anything, and so
/// did every one after it. A new song's folder that differs in nothing but
/// that sigma has the spelling the stick has, or an earlier song.
/// Capitals stay as they are where macOS knows both for one name itself, as
/// it does `ΝΙΚΟΣ` and `Νικος`, but not `ΝΙΚΟΣ` and `Νικοσ`.
///
/// `placements` are upstream's, each with whether its name is fixed and
/// whether it is the one the song has on the stick.
pub(crate) fn one_sigma(placements: &mut [(crate::Layout, bool, bool)], previous: Option<&Manifest>) {
    let greek = |audio: &str| audio.contains(['σ', 'ς', 'Σ']);
    let mut spellings = BTreeMap::<String, String>::new();
    let mut settle = |audio: &str| {
        let (folders, file) = audio.rsplit_once('/').unwrap_or(("", audio));
        let mut path = String::new();
        for folder in folders.split('/').filter(|folder| !folder.is_empty()) {
            let here = format!("{path}/{folder}");
            let key = crate::path_key(&here);
            let first = spellings.entry(key.replace('ς', "σ")).or_insert_with(|| here.clone());
            path = if crate::path_key(first) == key { here } else { first.clone() };
        }
        format!("{path}/{file}")
    };
    for old in previous.into_iter().flat_map(|manifest| &manifest.tracks).filter(|old| greek(&old.audio)) {
        settle(&old.audio);
    }
    for (place, ..) in placements.iter().filter(|(place, fixed, _)| *fixed && greek(&place.audio)) {
        settle(&place.audio);
    }
    for (place, ..) in placements.iter_mut().filter(|(place, fixed, on_stick)| !fixed && !on_stick && greek(&place.audio)) {
        place.audio = settle(&place.audio);
    }
}

/// The songs whose source is another recording than the one on the stick.
fn replaced(tracks: &[SourceTrack], previous: Option<&Manifest>, unchanged: &BTreeSet<String>) -> BTreeSet<String> {
    let inputs = previous.and_then(|manifest| manifest.generation.as_ref()).map(|generation| &generation.inputs);
    let recorded: BTreeMap<_, _> = previous.into_iter().flat_map(|manifest| &manifest.tracks).map(|track| (track.key(), track)).collect();
    tracks.iter().filter(|track| !track.source_unavailable && !track.device.as_ref().is_some_and(|device| device.preserve)).filter_map(|track| {
        let source = track.source_path.to_string_lossy();
        let key = crate::track_key(track.id, &source);
        let old = recorded.get(&key).filter(|old| !old.in_place && old.preserved != Some(true) && !unchanged.contains(&key))?;
        let now = incremental::revision(&track.source_path).ok().flatten()?;
        // The receipt for this source is this song's only if it was the song's source then.
        let same = match inputs.and_then(|inputs| inputs.get(&*source)).filter(|_| old.source == source) {
            Some(then) => then.as_ref() == Some(&now),
            None => std::fs::metadata(&track.source_path).is_ok_and(|meta| crate::source_stamp(&meta) == (old.size, old.modified)),
        };
        (!same).then_some(key)
    }).collect()
}

/// The numbers the stick's covers have before a sync. The old libraries show
/// them until they are replaced, so a number goes on with its own picture, or
/// with the new one of the only songs that had it, and to no other cover in
/// the same sync.
pub(crate) struct Covers<'a> {
    /// Each number, with the one picture all its songs have now, if they do.
    numbers: BTreeMap<u32, Option<&'a Path>>,
    recipes: Option<&'a BTreeMap<String, String>>,
    root_name: &'a str,
}

impl<'a> Covers<'a> {
    pub(crate) fn new(tracks: &'a [SourceTrack], previous: Option<&'a Manifest>, root_name: &'a str) -> Self {
        let now: BTreeMap<_, _> = tracks.iter().filter_map(|track| Some((crate::track_key(track.id, &track.source_path.to_string_lossy()), track.artwork.as_deref()?))).collect();
        let mut numbers = BTreeMap::new();
        for old in previous.into_iter().flat_map(|manifest| &manifest.tracks) {
            let image = now.get(&old.key()).copied();
            numbers.entry(crate::artwork_id_from_path(&old.artwork)).and_modify(|one| if *one != image { *one = None; }).or_insert(image);
        }
        numbers.remove(&0);
        let recipes = previous.and_then(|manifest| manifest.generation.as_ref()).map(|generation| &generation.artwork_recipes);
        Self { numbers, recipes, root_name }
    }

    /// Whether `image` may go under `number`, which one of its songs had.
    pub(crate) fn may_keep(&self, image: &Path, number: u32) -> bool {
        self.numbers.get(&number).is_none_or(|one| *one == Some(image)) || self.recipes.and_then(|recipes| recipes.get(&format!("{}/Artwork/{number}", self.root_name)))
            .is_some_and(|then| recipe(image, number).is_ok_and(|now| now == *then))
    }

    /// Keeps every number still free from the covers new to the stick.
    pub(crate) fn hold(&self, numbers: &mut crate::Intern) {
        for number in self.numbers.keys() {
            numbers.names.entry(*number).or_default();
        }
    }
}

/// What the export records of a cover's four files.
fn recipe(image: &Path, number: u32) -> crate::Result<String> {
    let sources = crate::artwork_names(number).map(|(_, medium)| crate::artwork_source(image, medium));
    incremental::digest(&sources.iter().map(|source| Ok((fork_sources::name(source), incremental::revision(source)?))).collect::<std::io::Result<Vec<_>>>()?)
}

/// Whether an analysis file is still the one the record's sync wrote. For a
/// set finished after a pull: its record has no receipts, and the files of a
/// song that then moves on would stay on the stick for good.
pub(crate) fn still_ours(destination: &Path, previous: Option<&Manifest>, file: &str) -> bool {
    let file = Path::new(file);
    let (Some(folder), Some(extension)) = (file.parent(), file.extension().and_then(|extension| extension.to_str())) else { return false };
    previous.into_iter().flat_map(|manifest| &manifest.tracks)
        .filter(|track| Path::new(track.anlz_dir.trim_start_matches('/')) == folder)
        .filter_map(|track| track.analysis_hashes.get(extension))
        .any(|then| std::fs::read(destination.join(file)).is_ok_and(|bytes| crate::manifest::hash(&bytes) == *then))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_disk_itself_refuses_is_a_scrap() {
        use crate::ExportError;
        #[cfg(unix)]
        assert!(is_scrap(&ExportError::Io(std::io::Error::from_raw_os_error(22))));
        assert!(!is_scrap(&ExportError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "a malformed journal"))));
        assert!(!is_scrap(&ExportError::Io(std::io::Error::from_raw_os_error(5))));
    }

    /// On FAT a pull can leave a folder that waits for its name, and a repair makes that an empty file.
    #[test]
    fn a_blank_stick_with_the_name_of_a_folder_left_on_it_is_still_blank() {
        for (name, bytes, blank) in [(".rbxport-new-7", None, true), (".rbxport-new-7", Some(&b""[..]), true), (".rbxport-new-7", Some(b"x"), false), (".rbxport-new-x", Some(b""), false), ("empty.mp3", Some(b""), false)] {
            for above in ["Contents", "PIONEER"] {
                let stick = tempfile::tempdir().unwrap();
                let at = stick.path().join(above).join(name);
                std::fs::create_dir_all(stick.path().join(above)).unwrap();
                match bytes { Some(bytes) => std::fs::write(at, bytes).unwrap(), None => std::fs::create_dir(at).unwrap() }
                assert_eq!(crate::empty_history_export_tree(stick.path(), "PIONEER").unwrap(), blank, "{above}/{name}, {bytes:?}");
            }
        }
    }

    /// Which of the songs with these sizes keep their old name, when so much is `free` and the sync still writes `rest`.
    fn fits(sizes: &[u64], copied: &[u64], room: Room, rest: u64) -> Vec<String> {
        let stage = tempfile::tempdir().unwrap();
        let names: Vec<_> = sizes.iter().chain(copied).enumerate().map(|(at, size)| (PathBuf::from(format!("Contents/{at}/Old/{size}")), PathBuf::from(format!("Contents/{at}/New/{size}")), *size)).collect();
        let mut songs: Vec<Renamed<'_>> = names.iter().map(|(from, to, size)| Renamed { from, to, size: *size }).collect();
        let copied = songs.split_off(sizes.len());
        that_fit(room, stage.path(), rest, &copied, songs).iter().map(|path| path.file_name().unwrap().to_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn as_many_renamed_songs_keep_their_old_name_as_fit() {
        const MB: u64 = 1_000_000;
        let spare = 64 * 1024 * 1024;
        let room = |free| Room { free: spare + free, unit: 32 * 1024 };
        let sizes = [30 * MB, 10 * MB, 50 * MB, 20 * MB];
        assert_eq!(fits(&sizes, &[], room(110 * MB), 0).len(), 4, "with all their sizes and 64 MB free, all of them do");
        assert_eq!(fits(&sizes, &[], room(110 * MB - 1), 0), ["10000000", "20000000", "30000000"]);
        assert_eq!(fits(&sizes, &[], room(59 * MB), 0), ["10000000", "20000000"]);
        assert_eq!(fits(&sizes, &[], room(9 * MB), 0), [""; 0]);
        assert_eq!(fits(&sizes, &[], Room { free: spare - 1, unit: 4096 }, 0), [""; 0]);
        // Upstream copies a song whose old name is taken, whatever that leaves for the others.
        assert_eq!(fits(&sizes, &[45 * MB], room(59 * MB), 0), ["10000000"]);
        assert_eq!(fits(&sizes, &[70 * MB], room(59 * MB), 0), [""; 0]);
    }

    /// Else a sync that has the room it asked for would be refused for these copies.
    #[test]
    fn a_second_copy_never_takes_the_room_of_the_sync_itself() {
        let room = Room { free: 65 * 1024 * 1024, unit: 128 * 1024 };
        // Libraries of 60 MB, and songs that are far smaller than a block, each in a folder of its own.
        let (sizes, rest) = (vec![1; 1000], 60 * 1024 * 1024);
        let kept = fits(&sizes, &[], room, rest).len() as u64;
        // A block for the song and one for its companion, and the same for two folders where it goes and two where it was.
        let each = (2 + 2 * 2 + 2 * 2) * room.unit;
        assert!(kept > 0 && kept <= (room.free - rest) / each, "{kept} songs");
        assert_eq!(fits(&sizes, &[], room, room.free + 1), [""; 0]);
    }

    #[test]
    fn songs_arrive_before_the_libraries_and_leave_after_them() {
        let (stick, stage) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let put = |root: &Path, path: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), b"x").unwrap();
        };
        let old = ["Contents/a/gone.mp3", "PIONEER/USBANLZ/P1/ANLZ0000.DAT", "PIONEER/rekordbox/export.pdb", "PIONEER/rekordbox/exportLibrary.db", "PIONEER/rekordbox/exportLibrary.db-wal"];
        let new = ["Contents/z/new.mp3", "PIONEER/USBANLZ/P1/ANLZ0000.DAT", "PIONEER/rbxport/manifest.json", "PIONEER/rekordbox/export.pdb", "PIONEER/rekordbox/exportExt.pdb", "PIONEER/rekordbox/exportLibrary.db"];
        old.iter().for_each(|path| put(stick.path(), path));
        new.iter().for_each(|path| put(stage.path(), path));
        let moved = [PathBuf::from("Contents/b/renamed.mp3")].into();
        let mut files: Vec<PathBuf> = old.iter().chain(&new).chain(&["Contents/b/renamed.mp3", "PIONEER/rekordbox/exportLibrary.db-shm"]).map(PathBuf::from).collect();
        sort(&mut files, stick.path(), stage.path(), &moved);
        let files: Vec<_> = files.iter().map(|path| path.to_str().unwrap()).collect();
        assert_eq!(files, [
            "Contents/z/new.mp3",
            "PIONEER/USBANLZ/P1/ANLZ0000.DAT",
            "Contents/b/renamed.mp3",
            "PIONEER/rekordbox/exportLibrary.db-shm",
            "PIONEER/rekordbox/exportLibrary.db-wal",
            "PIONEER/rekordbox/exportLibrary.db",
            "PIONEER/rekordbox/exportExt.pdb",
            "PIONEER/rekordbox/export.pdb",
            "PIONEER/rbxport/manifest.json",
            "Contents/a/gone.mp3",
        ]);
    }
}
