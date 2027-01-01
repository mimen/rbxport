//! The disks, listed without waiting for a service of macOS.
//!
//! Upstream lists them through `sysinfo`, which also asks macOS how much room
//! each could make, and then asks Disk Arbitration what each one is. Either
//! has taken up to seventeen seconds on a Mac with a backup under way, and a
//! stick that was plugged in was not shown until then.
//!
//! So here the kernel says which disks there are and how full, which is always
//! at hand, and Disk Arbitration is not asked but listened to. It tells every
//! listener about a disk as it mounts it, also when it answers nobody. Only a
//! disk it did not tell about within [`PATIENCE`] is asked for, as upstream does.

use rbl_devices::survey::DiskDecision;
use rbl_devices::Device;

/// How long to wait to be told of a disk that is there. It comes about when the disk does.
#[cfg(target_os = "macos")]
const PATIENCE: std::time::Duration = std::time::Duration::from_millis(1500);

/// [`rbl_devices::list`].
#[must_use]
pub fn list() -> Vec<Device> {
    surveyed().0
}

/// [`rbl_devices::list_surveyed`].
#[must_use]
pub fn surveyed() -> (Vec<Device>, Vec<DiskDecision>) {
    #[cfg(target_os = "macos")]
    if std::env::var_os(rbl_devices::FAKE_VOLUMES).is_none() {
        if let Some(disks) = macos::disks() {
            let decisions = rbl_devices::survey::decide(&disks, dirs::home_dir().as_deref());
            return (macos::devices(disks), decisions);
        }
    }
    rbl_devices::list_surveyed()
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CString, OsString};
    use std::mem::{size_of, MaybeUninit};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::ptr;

    use rbl_devices::survey::{decide, DiskEntry};
    use rbl_devices::Device;

    use super::told;

    /// Every disk a person sees, or `None` when the kernel does not say.
    pub(super) fn disks() -> Option<Vec<DiskEntry>> {
        told::listen();
        Some(mounted()?.into_iter().map(entry).collect())
    }

    /// The ones to offer, as upstream makes them of its entries.
    pub(super) fn devices(disks: Vec<DiskEntry>) -> Vec<Device> {
        let mut devices: Vec<Device> = disks.into_iter()
            .filter(|disk| decide(std::slice::from_ref(disk), None).iter().any(|decision| decision.offered))
            .map(|disk| Device {
                name: disk.mount_point.file_name().map_or(disk.name, |name| name.to_string_lossy().into_owned()),
                total_bytes: disk.total_bytes,
                free_bytes: disk.free_bytes,
                file_system: fat_variant(&disk.mount_point, &disk.file_system).unwrap_or(disk.file_system),
                removable: disk.removable,
                volume_id: rbl_devices::volume_id(&disk.mount_point),
                mount_point: disk.mount_point,
            })
            .collect();
        devices.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        devices.dedup_by(|a, b| a.mount_point == b.mount_point);
        devices
    }

    /// `FAT32` of Disk Arbitration's `MS-DOS (FAT32)`, where the mount only says `msdos`.
    fn fat_variant(at: &Path, file_system: &str) -> Option<String> {
        if !["msdos", "fat"].iter().any(|fat| file_system.eq_ignore_ascii_case(fat)) { return None; }
        Some(told::of(at)?.kind?.strip_prefix("MS-DOS (")?.strip_suffix(')')?.to_owned())
    }

    struct Mount {
        at: PathBuf,
        file_system: String,
        total_bytes: u64,
        free_bytes: u64,
    }

    /// The mounts a person sees: not the system's hidden ones, and nothing on a network. As `sysinfo` has it.
    #[allow(unsafe_code, reason = "Darwin writes its mount table into the caller's memory")]
    fn mounted() -> Option<Vec<Mount>> {
        // The table can grow between its count and its copy.
        (0..5).find_map(|_| {
            // SAFETY: without a buffer this only counts.
            let count = unsafe { libc::getfsstat(ptr::null_mut(), 0, libc::MNT_NOWAIT) };
            let capacity = usize::try_from(count).ok()?.checked_add(1)?;
            let bytes = libc::c_int::try_from(capacity.checked_mul(size_of::<libc::statfs>())?).ok()?;
            let mut table = vec![MaybeUninit::<libc::statfs>::uninit(); capacity];
            // SAFETY: the buffer is aligned and holds `bytes` bytes.
            let written = usize::try_from(unsafe { libc::getfsstat(table.as_mut_ptr().cast(), bytes, libc::MNT_NOWAIT) }).ok()?;
            if written == 0 || written >= capacity { return None; }
            Some(table.get(..written)?.iter()
                // SAFETY: the kernel wrote this many whole records.
                .map(|disk| unsafe { disk.assume_init_ref() })
                .filter(|disk| is(disk, libc::MNT_LOCAL) && !is(disk, libc::MNT_DONTBROWSE) && text(&disk.f_mntfromname).as_bytes().starts_with(b"/dev/"))
                .map(|disk| {
                    let at = PathBuf::from(text(&disk.f_mntonname));
                    // What the table has of the free space can be old. A disk that has just gone keeps it.
                    let now = room(&at).unwrap_or(*disk);
                    let block = u64::from(now.f_bsize);
                    Mount { at, file_system: text(&disk.f_fstypename).to_string_lossy().into_owned(), total_bytes: now.f_blocks * block, free_bytes: now.f_bavail * block }
                }).collect())
        })
    }

    #[allow(clippy::cast_sign_loss, reason = "The flags are one bit each")]
    fn is(disk: &libc::statfs, flag: libc::c_int) -> bool {
        disk.f_flags & flag as u32 != 0
    }

    #[allow(unsafe_code, reason = "statfs writes into the caller's memory")]
    fn room(at: &Path) -> Option<libc::statfs> {
        let path = CString::new(at.as_os_str().as_bytes()).ok()?;
        let mut said = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: a path that ends in nul, and memory for one record, which is whole when the answer is 0.
        unsafe { (libc::statfs(path.as_ptr(), said.as_mut_ptr()) == 0).then(|| said.assume_init()) }
    }

    fn text(field: &[libc::c_char]) -> OsString {
        OsString::from_vec(field.iter().take_while(|&&byte| byte != 0).flat_map(|byte| byte.to_ne_bytes()).collect())
    }

    fn entry(mount: Mount) -> DiskEntry {
        // Upstream offers none of the system's own, whatever they are on.
        let system = ["/System", "/private"].iter().any(|own| mount.at.starts_with(own)) || mount.at == Path::new("/");
        let said = if system { told::so_far(&mount.at) } else { told::of(&mount.at) };
        DiskEntry {
            name: said.as_ref().and_then(|disk| disk.name.clone()).unwrap_or_default(),
            file_system: mount.file_system,
            total_bytes: mount.total_bytes,
            free_bytes: mount.free_bytes,
            removable: said.as_ref().is_some_and(|disk| disk.removable),
            external: !system && said.is_some_and(|disk| disk.external),
            mount_point: mount.at,
        }
    }
}

/// What Disk Arbitration tells about the disks.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Disk Arbitration is C; what it returns is held by a CFRetained")]
#[allow(dead_code, reason = "Upstream's file also names a volume, which is not needed here")]
mod told {
    use std::collections::HashMap;
    use std::ffi::{c_void, CStr};
    use std::path::PathBuf;
    use std::ptr::{self, NonNull};
    use std::sync::Once;
    use std::time::Instant;

    use objc2_core_foundation::CFArray;
    use objc2_disk_arbitration::{
        kDADiskDescriptionMediaEjectableKey, kDADiskDescriptionVolumeNameKey, kDADiskDescriptionVolumeTypeKey, kDADiskDescriptionWatchVolumePath,
        DARegisterDiskAppearedCallback, DARegisterDiskDescriptionChangedCallback, DARegisterDiskDisappearedCallback,
    };
    use parking_lot::{Condvar, Mutex};

    // Upstream's own rules for what is a stick, which it keeps to itself.
    include!("../../../crates/rbl-devices/src/external/macos.rs");

    /// A disk as it was told.
    #[derive(Clone, Debug)]
    pub(super) struct Disk {
        at: PathBuf,
        pub name: Option<String>,
        /// `MS-DOS (FAT32)` and the like.
        pub kind: Option<String>,
        pub removable: bool,
        pub external: bool,
        /// Which device it is on, to tell the startup disk.
        device: Option<String>,
    }

    #[derive(Default)]
    struct Heard {
        /// By name, such as `disk6s1`.
        disks: HashMap<String, Disk>,
        /// Where a disk was waited for in vain. It is not waited for again until something is told of it.
        silent: Vec<PathBuf>,
    }

    static HEARD: Mutex<Option<Heard>> = Mutex::new(None);
    static NEWS: Condvar = Condvar::new();

    /// Begins to listen, once. It first tells of the disks that are there.
    pub(super) fn listen() {
        static BEGUN: Once = Once::new();
        BEGUN.call_once(|| {
            *HEARD.lock() = Some(Heard::default());
            // By itself, because beginning is a question too.
            let _ = std::thread::Builder::new().name("disks".into()).spawn(|| {
                // SAFETY: the callbacks are functions that stay, and use no context. The session stays as
                // well, below, and the queue with it.
                unsafe {
                    let Some(session) = DASession::new(None) else { return };
                    DARegisterDiskAppearedCallback(&session, None, Some(appeared), ptr::null_mut());
                    DARegisterDiskDescriptionChangedCallback(&session, None, Some(kDADiskDescriptionWatchVolumePath), Some(changed), ptr::null_mut());
                    DARegisterDiskDisappearedCallback(&session, None, Some(disappeared), ptr::null_mut());
                    session.set_dispatch_queue(Some(&dispatch2::DispatchQueue::new("rbxport.disks", None)));
                    std::mem::forget(session);
                }
            });
        });
    }

    unsafe extern "C-unwind" fn appeared(disk: NonNull<DADisk>, _: *mut c_void) {
        // SAFETY: a live disk for as long as the callback runs.
        hear(unsafe { disk.as_ref() });
    }

    unsafe extern "C-unwind" fn changed(disk: NonNull<DADisk>, _: NonNull<CFArray>, _: *mut c_void) {
        // SAFETY: a live disk for as long as the callback runs.
        hear(unsafe { disk.as_ref() });
    }

    unsafe extern "C-unwind" fn disappeared(disk: NonNull<DADisk>, _: *mut c_void) {
        // SAFETY: a live disk for as long as the callback runs.
        if let (Some(id), Some(heard)) = (id(unsafe { disk.as_ref() }), &mut *HEARD.lock()) { heard.disks.remove(&id); }
    }

    /// A disk that is told of brings its description along, so reading that asks nobody.
    fn hear(disk: &DADisk) {
        let Some(id) = id(disk) else { return };
        // SAFETY: a live disk, whose description has CFString keys and CF objects as values.
        let said = unsafe { disk.description() }.map(|said| unsafe { CFRetained::<CFDictionary>::cast_unchecked::<CFDictionary<CFString, CFType>>(said) });
        let disk = said.and_then(|said| describe(&said));
        if let Some(heard) = &mut *HEARD.lock() {
            if let Some(disk) = disk {
                heard.silent.retain(|at| *at != disk.at);
                heard.disks.insert(id, disk);
            } else {
                // It has no place any more, or none yet.
                heard.disks.remove(&id);
            }
        }
        NEWS.notify_all();
    }

    fn id(disk: &DADisk) -> Option<String> {
        // SAFETY: a live disk, whose name is a C string for as long as it lives.
        let name = unsafe { disk.bsd_name() };
        (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned())
    }

    /// Nothing for a disk that is not mounted. The same answers as [`read_mount`] has.
    fn describe(said: &CFDictionary<CFString, CFType>) -> Option<Disk> {
        // SAFETY: constants of the framework.
        let (internal, protocol, removable, network, device, path, ejectable, name, kind) = unsafe { (
            kDADiskDescriptionDeviceInternalKey, kDADiskDescriptionDeviceProtocolKey, kDADiskDescriptionMediaRemovableKey,
            kDADiskDescriptionVolumeNetworkKey, kDADiskDescriptionDevicePathKey, kDADiskDescriptionVolumePathKey,
            kDADiskDescriptionMediaEjectableKey, kDADiskDescriptionVolumeNameKey, kDADiskDescriptionVolumeTypeKey,
        ) };
        let yes = |key| Some(said.get(key)?.downcast::<CFBoolean>().ok()?.value());
        let text = |key| Some(said.get(key)?.downcast::<CFString>().ok()?.to_string());
        Some(Disk {
            at: said.get(path)?.downcast::<CFURL>().ok()?.to_file_path()?,
            name: text(name),
            kind: text(kind),
            removable: yes(ejectable) == Some(true) || yes(removable) == Some(true) || yes(internal) != Some(true),
            external: text(protocol).is_some_and(|protocol| is_external_media(yes(network), yes(internal), yes(removable), &protocol)),
            device: text(device),
        })
    }

    /// What was told of the disk at `at`, if anything.
    pub(super) fn so_far(at: &Path) -> Option<Disk> {
        HEARD.lock().as_ref().and_then(|heard| known(heard, at))
    }

    fn known(heard: &Heard, at: &Path) -> Option<Disk> {
        // The startup disk is not a stick, also when the Mac runs from one.
        let startup: Vec<&Disk> = heard.disks.values().filter(|disk| disk.at == Path::new("/") || disk.at == Path::new("/System/Volumes/Data")).collect();
        if startup.is_empty() { return None; }
        let disk = heard.disks.values().find(|disk| disk.at == at)?;
        let on_startup = shares_startup_device(disk.device.as_deref(), startup.iter().filter_map(|disk| disk.device.clone()));
        Some(Disk { external: disk.external && !on_startup, ..disk.clone() })
    }

    /// What is told of the disk at `at`, which is mounted. Asks only when nothing comes.
    pub(super) fn of(at: &Path) -> Option<Disk> {
        let until = Instant::now() + super::PATIENCE;
        let mut heard = HEARD.lock();
        loop {
            let now = heard.as_mut()?;
            if let Some(disk) = known(now, at) { return Some(disk); }
            if now.silent.iter().any(|silent| silent == at) { break; }
            if NEWS.wait_until(&mut heard, until).timed_out() {
                if let Some(heard) = heard.as_mut() { heard.silent.push(at.to_owned()); }
                break;
            }
        }
        drop(heard);
        tracing::info!("macOS did not tell about a disk, so it is asked");
        ask(at)
    }

    fn ask(at: &Path) -> Option<Disk> {
        // SAFETY: the default allocator. The session stays through the question.
        let session = unsafe { DASession::new(None) }?;
        Some(Disk { external: is_external(at), ..describe(&*mount_description(&session, at)?)? })
    }
}

#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use rbl_devices::survey::DiskEntry;

    use super::*;

    /// Upstream also has the Mac's own data volume, which is hidden and never offered.
    fn without_room(mut disks: Vec<DiskEntry>) -> Vec<DiskEntry> {
        disks.retain(|disk| disk.mount_point != std::path::Path::new("/System/Volumes/Data"));
        disks.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        for disk in &mut disks { disk.free_bytes = 0; }
        disks
    }

    #[test]
    fn they_are_the_disks_upstream_lists() {
        // Another program can mount or eject one between the two.
        let same = (0..5).any(|_| {
            let ours = without_room(macos::disks().unwrap());
            assert_ne!(ours, [], "macOS always has its own disk");
            ours == without_room(rbl_devices::survey::system_disks())
        });
        assert!(same, "ours: {:#?}\nupstream's: {:#?}", macos::disks(), rbl_devices::survey::system_disks());
    }

    #[test]
    fn the_offered_ones_are_upstreams() {
        let without_room = |mut devices: Vec<Device>| { for device in &mut devices { device.free_bytes = 0; } devices };
        assert!((0..5).any(|_| without_room(list()) == without_room(rbl_devices::list())));
    }

    #[test]
    fn a_disk_is_told_about_not_asked_for() {
        told::listen();
        assert!(told::of(std::path::Path::new("/")).is_some());
        // So every later look has it at once.
        assert!(told::so_far(std::path::Path::new("/")).is_some());
    }

    #[test]
    fn one_nobody_tells_about_is_waited_for_once() {
        told::listen();
        let nowhere = std::path::Path::new("/Volumes/rbxport has no such disk");
        assert!(told::of(nowhere).is_none());
        let again = std::time::Instant::now();
        assert!(told::of(nowhere).is_none());
        assert!(again.elapsed() < PATIENCE);
    }
}
