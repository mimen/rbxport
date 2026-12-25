//! Two names for one place, on real FAT32 and exFAT images: `stick.rs` can only
//! play that. The second name is written into the image by hand, as a pull
//! between the two halves of a rename leaves it.

use std::fs::File;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::durable::{flush, Publication};

/// Names that FAT keeps in its short form, so that they can be found there.
const JOURNAL: &str = "JOURNAL";
const OLD: [&str; 2] = ["B/OLD.MP3", "C/OLD.MP3"];
const NEW: [&str; 4] = ["B/SONG.MP3", "C/LAST.MP3", "C/NEW/ONE.MP3", "C/NEW/TWO.MP3"];

fn run(program: &str, args: &[&str]) -> String {
    let done = Command::new(program).args(args).output().unwrap();
    assert!(done.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&done.stderr));
    String::from_utf8(done.stdout).unwrap()
}

/// What a checker of macOS ends with, within a minute: on a damaged volume one can go on for good.
fn checker(program: &str, args: &[&str]) -> Option<i32> {
    let mut check = Command::new(program).args(args).stdout(std::process::Stdio::null()).spawn().unwrap();
    for _ in 0..600 {
        if let Some(done) = check.try_wait().unwrap() { return done.code(); }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    check.kill().unwrap();
    check.wait().unwrap();
    panic!("{program} {args:?} took more than a minute");
}

fn attach(args: &[&str], image: &Path) -> String {
    let said = run("hdiutil", &[&["attach", "-nobrowse", "-imagekey", "diskimage-class=CRawDiskImage"], args, &[image.to_str().unwrap()]].concat());
    said.split_whitespace().next().unwrap().to_owned()
}

/// The stick, plugged in.
struct Stick(PathBuf, String);

impl Drop for Stick {
    fn drop(&mut self) {
        if !Command::new("hdiutil").args(["detach", "-quiet", &self.1]).status().unwrap().success() { let _ = Command::new("hdiutil").args(["detach", "-quiet", "-force", &self.1]).status(); }
    }
}

/// The stick, unplugged.
struct Image {
    folder: tempfile::TempDir,
    fat: bool,
}

/// A name as it lies in the image.
struct Entry {
    name: String,
    /// The slots of 32 bytes it takes.
    slots: Vec<u64>,
    place: u32,
    folder: bool,
}

impl Image {
    fn new(fat: bool) -> Self {
        let image = Self { folder: tempfile::tempdir().unwrap(), fat };
        File::create(image.path()).unwrap().set_len(40 << 20).unwrap();
        let device = attach(&["-nomount"], &image.path());
        let raw = device.replace("/dev/disk", "/dev/rdisk");
        if fat { run("/sbin/newfs_msdos", &["-F", "32", "-c", "1", "-v", "TWICE", &raw]) } else { run("/sbin/newfs_exfat", &["-v", "TWICE", &raw]) };
        run("hdiutil", &["detach", "-quiet", &device]);
        image
    }

    fn path(&self) -> PathBuf {
        self.folder.path().join("stick.img")
    }

    fn mount(&self) -> Stick {
        let at = self.folder.path().canonicalize().unwrap().join("stick");
        std::fs::create_dir_all(&at).unwrap();
        let device = attach(&["-mountpoint", at.to_str().unwrap()], &self.path());
        Stick(at, device)
    }

    fn file(&self) -> File {
        File::options().read(true).write(true).open(self.path()).unwrap()
    }

    fn read<const N: usize>(&self, at: u64) -> [u8; N] {
        let mut bytes = [0; N];
        self.file().read_exact_at(&mut bytes, at).unwrap();
        bytes
    }

    fn number(&self, at: u64) -> u64 {
        u32::from_le_bytes(self.read(at)).into()
    }

    /// Bytes in a cluster, where the first one is, where their table is, and the cluster of the top folder.
    fn layout(&self) -> (u64, u64, u64, u32) {
        let boot: [u8; 512] = self.read(0);
        let short = |at: usize| u64::from(u16::from_le_bytes([boot[at], boot[at + 1]]));
        if self.fat {
            let (sector, table) = (short(11), short(14) * short(11));
            (sector * u64::from(boot[13]), table + u64::from(boot[16]) * self.number(36) * sector, table, self.number(44) as u32)
        } else {
            let sector = 1 << boot[108];
            (sector << boot[109], self.number(88) * sector, self.number(80) * sector, self.number(96) as u32)
        }
    }

    /// What the names of the folder at `place` are, and the slots left after them.
    fn list(&self, place: u32) -> (Vec<Entry>, Vec<u64>) {
        let (size, first, table, _) = self.layout();
        let mut clusters = vec![u64::from(place)];
        while self.fat {
            let next = self.number(table + 4 * clusters[clusters.len() - 1]) & 0x0FFF_FFFF;
            if !(2..0x0FFF_FFF7).contains(&next) { break; }
            clusters.push(next);
        }
        let slots: Vec<u64> = clusters.iter().flat_map(|cluster| (0..size / 32).map(move |slot| first + (cluster - 2) * size + slot * 32)).collect();
        let (mut found, mut at, mut start) = (Vec::new(), 0, 0);
        while at < slots.len() {
            let slot: [u8; 32] = self.read(slots[at]);
            let half = |at: usize| u32::from(u16::from_le_bytes([slot[at], slot[at + 1]]));
            at += 1;
            match slot[0] {
                0 => return (found, slots[at - 1..].to_vec()),
                0x85 if !self.fat => {
                    let end = at + usize::from(slot[1]);
                    let stream: [u8; 32] = self.read(slots[at]);
                    let name: Vec<u16> = slots[at + 1..end].iter().flat_map(|at| self.read::<32>(*at)[2..].chunks(2).map(|two| u16::from_le_bytes([two[0], two[1]])).collect::<Vec<_>>()).take(stream[3].into()).collect();
                    found.push(Entry { name: String::from_utf16(&name).unwrap(), slots: slots[at - 1..end].to_vec(), place: u32::from_le_bytes([stream[20], stream[21], stream[22], stream[23]]), folder: slot[4] & 0x10 != 0 });
                    at = end;
                }
                // A long name comes in slots of its own before the short one.
                _ if !self.fat || slot[0] != 0xE5 && slot[11] == 0x0F => continue,
                0xE5 | b'.' => {}
                _ if slot[11] & 8 != 0 => {}
                _ => {
                    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_owned();
                    let name = [text(&slot[..8]), text(&slot[8..11])].join(".");
                    found.push(Entry { name: name.trim_end_matches('.').to_owned(), slots: slots[start..at].to_vec(), place: half(20) << 16 | half(26), folder: slot[11] & 0x10 != 0 });
                }
            }
            start = at;
        }
        (found, Vec::new())
    }

    fn find(&self, path: &str) -> Entry {
        let mut place = self.layout().3;
        let mut found = None;
        for part in path.split('/') {
            let entry = self.list(place).0.into_iter().find(|entry| entry.name == part).unwrap_or_else(|| panic!("no {part} of {path} in the image"));
            place = entry.place;
            found = Some(entry);
        }
        found.unwrap()
    }

    /// Gives what is at `path` the name `twin` as well.
    fn twice(&self, path: &str, twin: &str) {
        let (entry, free) = (self.find(path), self.list(self.find(twin.rsplit_once('/').unwrap().0).place).1);
        assert!(entry.slots.len() <= free.len(), "no room for {twin}");
        for (from, to) in entry.slots.iter().zip(free) { self.file().write_all_at(&self.read::<32>(*from), to).unwrap(); }
    }

    /// Marks the stick as pulled while it was in use, or as ejected. macOS repairs the first before it mounts it.
    fn mark(&self, pulled: bool) {
        let (_, first, table, _) = self.layout();
        if self.fat {
            for table in [table, table + (first - table) / 2] {
                let mark = self.number(table + 4) as u32;
                self.file().write_all_at(&if pulled { mark & !0x0800_0000 } else { mark | 0x0800_0000 }.to_le_bytes(), table + 4).unwrap();
            }
        } else {
            let [mark] = self.read(106);
            self.file().write_all_at(&[if pulled { mark | 2 } else { mark & !2 }], 106).unwrap();
        }
    }

    /// The folders below the one at `place` that say they are in another than they are. Only on FAT they say it.
    fn astray(&self, place: u32, above: &str) -> Vec<String> {
        let (size, first, _, root) = self.layout();
        self.list(place).0.into_iter().filter(|entry| entry.folder).flat_map(|entry| {
            let name = format!("{above}{}", entry.name);
            let up: [u8; 32] = self.read(first + u64::from(entry.place - 2) * size + 32);
            let half = |at: usize| u32::from(u16::from_le_bytes([up[at], up[at + 1]]));
            let says = half(20) << 16 | half(26);
            let wrong = &up[..11] != b"..         " || says != if place == root { 0 } else { place };
            let mut found = self.astray(entry.place, &format!("{name}/"));
            if wrong { found.push(format!("{name} is in {place} and says {says}")); }
            found
        }).collect()
    }

    /// The names below the folder at `place` whose place counts as free.
    fn dead(&self, place: u32, above: &str) -> Vec<String> {
        let (size, first, table, root) = self.layout();
        let taken = |place: u32| if self.fat { self.number(table + 4 * u64::from(place)) & 0x0FFF_FFFF != 0 } else {
            let map = (0..).map(|slot| self.read::<32>(first + u64::from(root - 2) * size + slot * 32)).find(|slot| slot[0] == 0x81).unwrap();
            let map = first + u64::from(u32::from_le_bytes([map[20], map[21], map[22], map[23]]) - 2) * size;
            let [byte] = self.read(map + u64::from(place - 2) / 8);
            byte >> ((place - 2) % 8) & 1 == 1
        };
        self.list(place).0.into_iter().filter(|entry| entry.place != 0).flat_map(|entry| {
            let name = format!("{above}{}", entry.name);
            if !taken(entry.place) { vec![name] } else if entry.folder { self.dead(entry.place, &format!("{name}/")) } else { Vec::new() }
        }).collect()
    }
}

fn song(path: &str) -> Vec<u8> {
    format!("{path} ").into_bytes().repeat(8000)
}

fn publish(root: &Path) -> Publication {
    let publication = Publication::new(root, JOURNAL).unwrap();
    for path in NEW {
        std::fs::create_dir_all(publication.stage().join(path).parent().unwrap()).unwrap();
        std::fs::write(publication.stage().join(path), song(path)).unwrap();
    }
    publication
}

/// Recovery removed one name and then the other. On FAT32 the second stayed, for a place that was free: every sync was
/// refused if it was a folder, and if it was a song, the next repair could cut down whatever had that place by then.
#[test]
#[ignore = "has macOS mount a damaged image, which may only happen when somebody asks for it. The pull model has the same sticks, in plain folders"]
fn a_new_folder_and_a_new_song_under_two_names_harm_nothing_on_a_real_stick() {
    for fat in [true, false] {
        let image = Image::new(fat);
        let paths = NEW.map(PathBuf::from);
        {
            let stick = image.mount();
            for path in OLD {
                std::fs::create_dir_all(stick.0.join(path).parent().unwrap()).unwrap();
                std::fs::write(stick.0.join(path), song(path)).unwrap();
            }
            publish(&stick.0).commit_retained(&paths).unwrap();
            for path in ["B/SONG.MP3", "C/LAST.MP3", "C/NEW"] { std::fs::rename(stick.0.join(path), stick.0.join(JOURNAL).join(path)).unwrap(); }
        }
        let doubled = ["B/SONG.MP3", "C/NEW"];
        for path in doubled { image.twice(&format!("{JOURNAL}/{path}"), path); }
        let left = std::fs::read(image.path()).unwrap();
        for pulled in [false, true] {
            let how = format!("{}, {}", if fat { "FAT32" } else { "exFAT" }, if pulled { "marked as pulled" } else { "marked clean" });
            std::fs::write(image.path(), &left).unwrap();
            image.mark(pulled);
            let places = doubled.map(|path| u64::from(image.find(path).place));
            {
                let stick = image.mount();
                // Recovery takes two names for one place when their numbers are equal. The number is the place, not made up from where the entry is.
                let numbers = |path: &str| [stick.0.join(path), stick.0.join(JOURNAL).join(path)].map(|path| path.metadata().map(|meta| if meta.len() > 0 { meta.ino() } else { 0 }).unwrap_or(0));
                for (path, place) in doubled.iter().zip(places) {
                    let found = numbers(path);
                    if pulled { assert!(found.contains(&place) && found.contains(&0), "{how}: {path} has {found:?} and is at {place}"); } else { assert_eq!(found, [place; 2], "{how}: {path}"); }
                }
                Publication::recover(&stick.0, JOURNAL).unwrap_or_else(|error| panic!("{how}: {error}"));
                // All of the old set, or all of the new one: a repair leaves one of two names, and that may be the one in place.
                let new = pulled && stick.0.join(NEW[0]).exists();
                for path in NEW { assert_eq!(std::fs::read(stick.0.join(path)).ok().map(|bytes| bytes == song(path)), new.then_some(true), "{how}: {path} after recovery"); }
                if Publication::validation_pending(&stick.0, JOURNAL) { Publication::finalize_pending(&stick.0, JOURNAL).unwrap(); }
                publish(&stick.0).commit(&paths).unwrap_or_else(|error| panic!("{how}, the next sync: {error}"));
                // One song for all that is free, so that it takes every place that was given back.
                let big = File::create(stick.0.join("C/BIG.MP3")).unwrap();
                let mut at = 0;
                while let Ok(written) = big.write_at(&[7; 1 << 16], at) { at += written as u64; }
                assert!(at > 30 << 20, "{how}: only {at} bytes were free");
                flush(&big).unwrap();
            }
            assert_eq!(image.dead(image.layout().3, ""), Vec::<String>::new(), "{how}: names for a place that is free");
            image.mark(true);
            let stick = image.mount();
            for path in OLD.iter().chain(&NEW) { assert!(std::fs::read(stick.0.join(path)).unwrap() == song(path), "{how}: {path} after the next repair"); }
            let big = std::fs::read(stick.0.join("C/BIG.MP3")).unwrap();
            assert!(big.len() > 30 << 20 && big.iter().all(|byte| *byte == 7), "{how}: the big song has {} bytes after the next repair", big.len());
        }
    }
}

/// Two artists that FAT takes for one can both be new in one sync, and nothing brings them into one spelling before.
#[test]
fn new_folders_in_two_spellings_are_one_on_a_real_stick() {
    let image = Image::new(true);
    let folders = ["Contents/ABBA/ONE", "Contents/Abba/TWO", "Contents/Bj\u{f6}rk/ONE", "Contents/Bjo\u{308}rk/TWO", "Contents/THIRD/ONE"];
    let songs = folders.map(|folder| format!("{folder}/SONG.MP3"));
    {
        let stick = image.mount();
        for name in ["WAITS", "THERE"] { std::fs::create_dir(stick.0.join(name)).unwrap(); }
        eprintln!("an empty folder that is renamed to another's name: {:?}", std::fs::rename(stick.0.join("WAITS"), stick.0.join("There")));
        // Pulled between two such folders: one is in the stage, and the next still waits.
        for left in [".rbxport-staging-old/Contents/ABBA", "Contents/.rbxport-new-7"] { std::fs::create_dir_all(stick.0.join(left)).unwrap(); }
        let publication = Publication::new(&stick.0, JOURNAL).unwrap();
        let left: Vec<_> = std::fs::read_dir(stick.0.join("Contents")).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!((left, stick.0.join(".rbxport-staging-old").exists()), (Vec::<std::ffi::OsString>::new(), false));
        publication.make_folders(&[Path::new("Contents")]).unwrap();
        publication.stage_folders(folders.map(PathBuf::from)).unwrap();
        // By their place, which they keep when they move. Else each would be made once more before the switch.
        for folder in folders {
            let made = super::place(publication.stage().join(folder).parent().unwrap()).unwrap();
            assert!(publication.written.1.lock().unwrap().contains(&made), "{folder}");
        }
        for song in &songs {
            publication.stage_folder(publication.stage().join(song).parent().unwrap()).unwrap();
            std::fs::write(publication.stage().join(song), super::image::song(song)).unwrap();
        }
        publication.commit(&songs.each_ref().map(PathBuf::from)).unwrap();
        for song in &songs { assert!(std::fs::read(stick.0.join(song)).unwrap() == super::image::song(song), "{song}"); }
        let mut names: Vec<_> = std::fs::read_dir(stick.0.join("Contents")).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).filter(|name| !name.starts_with("._")).collect();
        names.sort();
        assert_eq!(names.len(), 3, "{names:?}");
    }
    assert_eq!(image.astray(image.layout().3, ""), Vec::<String>::new());
}

/// What else writes to a stick makes its new folders in the stage itself: a backup that is put back, or the settings of a
/// blank stick.
#[test]
fn new_folders_that_were_made_in_the_stage_are_where_they_belong_too() {
    let image = Image::new(true);
    let files = ["Contents/A/COVER.JPG", "Contents/A/ONE/SONG.MP3", "Contents/A/TWO/SONG.MP3", "PIONEER/DEVSET.DAT", "PIONEER/USBANLZ/P001/0001/ANLZ.DAT"];
    {
        let stick = image.mount();
        std::fs::create_dir(stick.0.join("Contents")).unwrap();
        let publication = Publication::new(&stick.0, JOURNAL).unwrap();
        for file in files {
            std::fs::create_dir_all(publication.stage().join(file).parent().unwrap()).unwrap();
            std::fs::write(publication.stage().join(file), song(file)).unwrap();
        }
        publication.commit(&files.map(PathBuf::from)).unwrap();
        for file in files { assert!(std::fs::read(stick.0.join(file)).unwrap() == song(file), "{file}"); }
        for (folder, count) in [("Contents", 1), ("Contents/A", 3), ("PIONEER", 2)] {
            let names: Vec<_> = std::fs::read_dir(stick.0.join(folder)).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).filter(|name| !name.starts_with("._")).collect();
            assert_eq!(names.len(), count, "{folder}: {names:?}");
        }
    }
    assert_eq!(image.astray(image.layout().3, ""), Vec::<String>::new());
}

/// A repair of a pulled stick makes a folder in the journal say that it is there. Then it can't move whole any more.
#[test]
fn a_new_folder_that_a_repair_met_in_the_journal_is_where_it_belongs_too() {
    let image = Image::new(true);
    let astray = || image.astray(image.layout().3, "").into_iter().map(|said| said.split(' ').next().unwrap().to_owned()).collect::<Vec<_>>();
    {
        let stick = image.mount();
        for path in OLD {
            std::fs::create_dir_all(stick.0.join(path).parent().unwrap()).unwrap();
            std::fs::write(stick.0.join(path), song(path)).unwrap();
        }
        let publication = Publication::new(&stick.0, JOURNAL).unwrap();
        publication.stage_folders([PathBuf::from("C/NEW")]).unwrap();
        for path in NEW {
            std::fs::create_dir_all(publication.stage().join(path).parent().unwrap()).unwrap();
            std::fs::write(publication.stage().join(path), song(path)).unwrap();
        }
        publication.commit_retained(&NEW.map(PathBuf::from)).unwrap();
        for path in ["B/SONG.MP3", "C/LAST.MP3", "C/NEW"] { std::fs::rename(stick.0.join(path), stick.0.join(JOURNAL).join(path)).unwrap(); }
    }
    assert_eq!(astray(), ["JOURNAL/C/NEW"]);
    let image_file = image.path();
    checker("/sbin/fsck_msdos", &["-y", image_file.to_str().unwrap()]);
    assert_eq!(astray(), Vec::<String>::new(), "after the repair");
    assert_eq!(checker("/sbin/fsck_msdos", &["-n", image_file.to_str().unwrap()]), Some(0), "the repaired stick is not mounted");
    {
        let stick = image.mount();
        Publication::recover(&stick.0, JOURNAL).unwrap();
        if Publication::validation_pending(&stick.0, JOURNAL) { Publication::finalize_pending(&stick.0, JOURNAL).unwrap(); }
        for path in OLD.iter().chain(&NEW) { assert!(std::fs::read(stick.0.join(path)).unwrap() == song(path), "{path}"); }
        assert!(!stick.0.join(JOURNAL).exists());
    }
    assert_eq!(astray(), Vec::<String>::new(), "after recovery");
}

/// Bringing them there takes room for as many folders once more. A stick can fill up at any of them, and the error then
/// leaves it as it was.
#[test]
fn a_stick_that_fills_up_meanwhile_is_as_it_was() {
    let image = Image::new(true);
    let files = ["Contents/A/ONE/SONG.MP3", "Contents/A/TWO/SONG.MP3", "PIONEER/USBANLZ/P001/0001/ANLZ.DAT"];
    let old = "Contents/OLD/SONG.MP3";
    let stick = image.mount();
    std::fs::create_dir_all(stick.0.join(old).parent().unwrap()).unwrap();
    std::fs::write(stick.0.join(old), song(old)).unwrap();
    let names = |folder: &str| {
        let mut names: Vec<_> = std::fs::read_dir(stick.0.join(folder)).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).filter(|name| !name.starts_with('.') || name.starts_with(".rbxport-") && name != ".rbxport-write.lock").collect();
        names.sort();
        names
    };
    let big = File::create(stick.0.join("BIG.MP3")).unwrap();
    let before = (names(""), names("Contents"));
    let free = || fs2::available_space(&stick.0).unwrap() / 512;
    let (mut early, mut late) = (0, 0);
    for room in 0.. {
        assert!(room < 100, "it never goes through");
        big.set_len(0).unwrap();
        let publication = Publication::new(&stick.0, JOURNAL).unwrap();
        for file in files {
            std::fs::create_dir_all(publication.stage().join(file).parent().unwrap()).unwrap();
            std::fs::write(publication.stage().join(file), song(file)).unwrap();
        }
        big.set_len((free() - room) * 512).unwrap();
        let done = publication.commit(&files.map(PathBuf::from));
        let begun = stick.0.join(JOURNAL).exists();
        drop(publication);
        let Err(error) = done else { break };
        assert!(std::fs::read(stick.0.join(old)).unwrap() == song(old), "{room}: {error}");
        if begun {
            late += 1;
            big.set_len(0).unwrap();
            Publication::recover(&stick.0, JOURNAL).unwrap();
            for file in files { let _ = std::fs::remove_file(stick.0.join(file)); }
            for folder in ["Contents/A/ONE", "Contents/A/TWO", "Contents/A", "PIONEER/USBANLZ/P001/0001", "PIONEER/USBANLZ/P001", "PIONEER/USBANLZ", "PIONEER"] { let _ = std::fs::remove_dir(stick.0.join(folder)); }
        } else {
            early += 1;
            assert_eq!(error.kind(), std::io::ErrorKind::StorageFull, "{room}: {error}");
        }
        assert_eq!((names(""), names("Contents")), before, "{room}: {error}");
    }
    eprintln!("the stick was full {early} times before the switch-over and {late} times after it began");
    // The folders for the cues are four new ones, each of a block. Those of the songs gave theirs back by then.
    assert!(early >= 4, "{early}");
    for file in files { assert!(std::fs::read(stick.0.join(file)).unwrap() == song(file), "{file}"); }
    drop((big, stick));
    assert_eq!(image.astray(image.layout().3, ""), Vec::<String>::new());
}
