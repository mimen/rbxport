//! The disks, listed without asking macOS how much room each could make.
//!
//! Upstream lists them through `sysinfo`, which also asks that for every disk,
//! the Mac's own and a Time Machine disk among them. macOS works the answer
//! out anew, and has taken up to ten seconds for it, most of all while a
//! backup begins. A stick that was plugged in was not shown until then.
//!
//! This asks everything else the same way, so the same disks are offered, and
//! takes the plain free space, as `sysinfo` does for a disk without an answer.

use rbl_devices::survey::DiskDecision;
use rbl_devices::Device;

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
        if let Some(entries) = macos::entries() {
            let decisions = rbl_devices::survey::decide(&entries, dirs::home_dir().as_deref());
            return (macos::devices(entries), decisions);
        }
    }
    rbl_devices::list_surveyed()
}

/// Upstream's own answer to whether a disk is a stick, which it keeps to itself.
#[cfg(target_os = "macos")]
#[allow(dead_code, reason = "Only one of its two questions is asked here")]
#[path = "../../../crates/rbl-devices/src/external/macos.rs"]
mod external;

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "The mount table, CFURL and Disk Arbitration are C; what they return is held by a CFRetained or copied")]
mod macos {
    use std::ffi::{OsStr, OsString};
    use std::mem::{size_of, MaybeUninit};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::ptr;

    use objc2_core_foundation::{
        kCFURLVolumeAvailableCapacityKey, kCFURLVolumeIsBrowsableKey, kCFURLVolumeIsEjectableKey, kCFURLVolumeIsInternalKey,
        kCFURLVolumeIsLocalKey, kCFURLVolumeIsRemovableKey, kCFURLVolumeNameKey, kCFURLVolumeTotalCapacityKey,
        CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFURL,
    };
    use objc2_disk_arbitration::{kDADiskDescriptionVolumeTypeKey, DADisk, DASession};
    use rbl_devices::survey::{decide, DiskEntry};
    use rbl_devices::Device;

    /// Every disk macOS lists, or `None` when it does not say.
    pub(super) fn entries() -> Option<Vec<DiskEntry>> {
        let keys = Keys::new()?;
        Some(mounted()?.into_iter().filter_map(|(at, file_system)| entry(&keys, at, file_system)).collect())
    }

    /// The ones to offer, as upstream makes them of its entries.
    pub(super) fn devices(entries: Vec<DiskEntry>) -> Vec<Device> {
        let mut devices: Vec<Device> = entries.into_iter()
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

    /// Where each disk is and its file system, from what the kernel has at hand.
    fn mounted() -> Option<Vec<(PathBuf, String)>> {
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
            Some(table.get(..written)?.iter().map(|disk| {
                // SAFETY: the kernel wrote this many whole records.
                let disk = unsafe { disk.assume_init_ref() };
                (PathBuf::from(text(&disk.f_mntonname)), text(&disk.f_fstypename).to_string_lossy().into_owned())
            }).collect())
        })
    }

    fn text(field: &[libc::c_char]) -> OsString {
        OsString::from_vec(field.iter().take_while(|&&byte| byte != 0).flat_map(|byte| byte.to_ne_bytes()).collect())
    }

    struct Keys {
        all: CFRetained<CFArray<CFString>>,
        ejectable: &'static CFString,
        removable: &'static CFString,
        internal: &'static CFString,
        total: &'static CFString,
        free: &'static CFString,
        name: &'static CFString,
        browsable: &'static CFString,
        local: &'static CFString,
    }

    impl Keys {
        fn new() -> Option<Self> {
            // SAFETY: constants of the framework.
            let (ejectable, removable, internal, total, free, name, browsable, local) = unsafe { (
                kCFURLVolumeIsEjectableKey?, kCFURLVolumeIsRemovableKey?, kCFURLVolumeIsInternalKey?, kCFURLVolumeTotalCapacityKey?,
                kCFURLVolumeAvailableCapacityKey?, kCFURLVolumeNameKey?, kCFURLVolumeIsBrowsableKey?, kCFURLVolumeIsLocalKey?,
            ) };
            let all = CFArray::from_objects(&[ejectable, removable, internal, total, free, name, browsable, local]);
            Some(Self { all, ejectable, removable, internal, total, free, name, browsable, local })
        }
    }

    /// What `sysinfo` says of the disk at `at`, and nothing where it leaves one out.
    fn entry(keys: &Keys, at: PathBuf, file_system: String) -> Option<DiskEntry> {
        let url = CFURL::from_directory_path(&at)?;
        // SAFETY: an array of CFString keys, and no error is asked for.
        let said = unsafe { url.resource_properties_for_keys(Some(keys.all.as_opaque()), ptr::null_mut()) }?;
        // SAFETY: the answer has those keys, and CF objects as values.
        let said: CFRetained<CFDictionary<CFString, CFType>> = unsafe { CFRetained::cast_unchecked(said) };
        let yes = |key| Some(said.get(key)?.downcast::<CFBoolean>().ok()?.as_bool());
        let number = |key| u64::try_from(said.get(key)?.downcast::<CFNumber>().ok()?.as_i64()?).ok();
        if !yes(keys.browsable).unwrap_or(false) || !yes(keys.local).unwrap_or(true) { return None; }
        Some(DiskEntry {
            name: said.get(keys.name)?.downcast::<CFString>().ok()?.to_string(),
            file_system,
            total_bytes: number(keys.total)?,
            free_bytes: number(keys.free).unwrap_or(0),
            removable: yes(keys.ejectable).unwrap_or(false) || yes(keys.removable).unwrap_or(false) || !yes(keys.internal).unwrap_or(false),
            external: super::external::is_external(&at),
            mount_point: at,
        })
    }

    /// `FAT32` of Disk Arbitration's `MS-DOS (FAT32)`, where the mount only says `msdos`.
    fn fat_variant(at: &Path, file_system: &str) -> Option<String> {
        if !["msdos", "fat"].iter().any(|fat| file_system.eq_ignore_ascii_case(fat)) { return None; }
        let url = CFURL::from_directory_path(OsStr::from_bytes(at.as_os_str().as_bytes()))?;
        // SAFETY: the default allocator, a live session and a file URL. The
        // description has CFString keys, and the one asked for is a constant.
        let (said, key) = unsafe {
            let session = DASession::new(None)?;
            let said = DADisk::from_volume_path(None, &session, &url)?.description()?;
            (CFRetained::<CFDictionary>::cast_unchecked::<CFDictionary<CFString, CFType>>(said), kDADiskDescriptionVolumeTypeKey)
        };
        let kind = said.get(key)?.downcast::<CFString>().ok()?.to_string();
        Some(kind.strip_prefix("MS-DOS (")?.strip_suffix(')')?.to_owned())
    }
}

#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use rbl_devices::survey::DiskEntry;

    use super::*;

    fn without_room(mut disks: Vec<DiskEntry>) -> Vec<DiskEntry> {
        disks.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        for disk in &mut disks { disk.free_bytes = 0; }
        disks
    }

    #[test]
    fn they_are_the_disks_upstream_lists() {
        // Another program can mount or eject one between the two.
        let same = (0..5).any(|_| {
            let ours = without_room(macos::entries().unwrap());
            assert_ne!(ours, [], "macOS always has its own disk");
            ours == without_room(rbl_devices::survey::system_disks())
        });
        assert!(same, "ours: {:#?}\nupstream's: {:#?}", macos::entries(), rbl_devices::survey::system_disks());
    }

    #[test]
    fn the_offered_ones_are_upstreams() {
        let without_room = |mut devices: Vec<Device>| { for device in &mut devices { device.free_bytes = 0; } devices };
        assert!((0..5).any(|_| without_room(list()) == without_room(rbl_devices::list())));
    }
}
