//! What kind of disk a path is on, so the database can be kept off slow or removable ones.

use std::path::Path;

#[cfg(any(target_os = "macos", test))]
mod macos;

/// The kind of disk a library lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    /// A fixed, non-rotational disk (an internal SSD / NVMe).
    Internal,
    /// A removable disk, or one attached over USB.
    Removable,
    /// A spinning disk (seek penalty), internal or external.
    Rotational,
    /// A network share.
    Network,
    /// The OS could not say.
    Unknown,
}

/// A drive classification with a short sentence for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    pub kind: DriveKind,
    pub detail: String,
}

/// Whether the live database of a library on this drive belongs on a local disk instead.
pub fn recommends_local_database(kind: DriveKind) -> bool {
    kind != DriveKind::Internal
}

/// Classifies the disk that holds `path` (which must exist; the nearest existing parent is used).
pub fn drive_info(path: &Path) -> DriveInfo {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) => probe = parent,
            None => break,
        }
    }
    let kind = platform::kind_of(probe);
    let detail = match kind {
        DriveKind::Internal => "an internal solid-state disk",
        DriveKind::Removable => "a removable or USB disk",
        DriveKind::Rotational => "a spinning hard disk",
        DriveKind::Network => "a network share",
        DriveKind::Unknown => "a disk Suzaku cannot identify",
    };
    DriveInfo {
        kind,
        detail: detail.to_string(),
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::DriveKind;
    use std::path::Path;

    /// `major:minor` and the mount's filesystem type for the mount that holds `path`.
    fn mount_of(path: &Path) -> Option<(String, String)> {
        let path = std::fs::canonicalize(path).ok()?;
        let info = std::fs::read("/proc/self/mountinfo").ok()?;
        match_mount(&path, &String::from_utf8_lossy(&info))
    }

    fn match_mount(path: &Path, info: &str) -> Option<(String, String)> {
        let mut best: Option<(usize, String, String)> = None;
        for line in info.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let mut fields = left.split_ascii_whitespace();
            let (Some(devno), Some(mount), Some(fstype)) = (
                fields.nth(2),
                fields.nth(1),
                right.split_ascii_whitespace().next(),
            ) else {
                continue;
            };
            let mount_point = mount
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\");
            if path.starts_with(&mount_point)
                && best
                    .as_ref()
                    .is_none_or(|(len, _, _)| mount_point.len() >= *len)
            {
                best = Some((mount_point.len(), devno.to_owned(), fstype.to_owned()));
            }
        }
        best.map(|(_, devno, fstype)| (devno, fstype))
    }

    #[test]
    fn malformed_mounts_do_not_mask_a_more_specific_share() {
        let info = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\ninvalid\n2 1 - x\n\
                    3 1 0:48 / /media/Photo\\040Disk rw - cifs //server/path rw\n";
        assert_eq!(
            match_mount(Path::new("/media/Photo Disk/photos"), info),
            Some(("0:48".into(), "cifs".into()))
        );
        assert_eq!(
            match_mount(Path::new("/media/Photo Diskette"), info),
            Some(("8:1".into(), "ext4".into()))
        );
    }

    pub fn kind_of(path: &Path) -> DriveKind {
        let Some((devno, fstype)) = mount_of(path) else {
            return DriveKind::Unknown;
        };
        if matches!(
            fstype.as_str(),
            "nfs" | "nfs4" | "cifs" | "smb3" | "smbfs" | "fuse.sshfs"
        ) {
            return DriveKind::Network;
        }
        // /sys/dev/block/<maj:min> → the partition; its parent is the whole disk.
        let Ok(dev) = std::fs::canonicalize(format!("/sys/dev/block/{devno}")) else {
            return DriveKind::Unknown;
        };
        let disk = if dev.join("queue").is_dir() {
            dev.clone()
        } else {
            dev.parent().map(Path::to_path_buf).unwrap_or(dev.clone())
        };
        let read = |name: &str| {
            std::fs::read_to_string(disk.join(name))
                .ok()
                .map(|s| s.trim().to_string())
        };
        let usb = disk.to_string_lossy().contains("/usb");
        if usb || read("removable").as_deref() == Some("1") {
            return DriveKind::Removable;
        }
        match read("queue/rotational").as_deref() {
            Some("1") => DriveKind::Rotational,
            Some("0") => DriveKind::Internal,
            _ => DriveKind::Unknown,
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::DriveKind;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    type Handle = isize;
    const INVALID_HANDLE_VALUE: Handle = -1;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const FILE_SHARE_READ_WRITE: u32 = 3;
    const OPEN_EXISTING: u32 = 3;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const STORAGE_DEVICE_PROPERTY: u32 = 0;
    const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
    const BUS_TYPE_USB: u32 = 7;

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional: [u8; 1],
    }

    unsafe extern "system" {
        fn GetVolumePathNameW(file: *const u16, buffer: *mut u16, len: u32) -> i32;
        fn GetDriveTypeW(root: *const u16) -> u32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn DeviceIoControl(
            device: Handle,
            code: u32,
            input: *const core::ffi::c_void,
            input_len: u32,
            output: *mut core::ffi::c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn query(handle: Handle, property: u32, out: &mut [u8], required: u32) -> bool {
        let q = StoragePropertyQuery {
            property_id: property,
            query_type: 0,
            additional: [0],
        };
        let mut returned = 0u32;
        // SAFETY: `q` and `out` are valid for the lengths passed; the handle is open.
        unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const q).cast(),
                size_of::<StoragePropertyQuery>() as u32,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut returned,
                core::ptr::null_mut(),
            ) != 0
                && returned >= required
        }
    }

    pub fn kind_of(path: &Path) -> DriveKind {
        let Ok(path) = std::fs::canonicalize(path) else {
            return DriveKind::Unknown;
        };
        let mut volume = [0u16; 512];
        // SAFETY: the buffer length is passed; both strings are NUL-terminated.
        let ok = unsafe { GetVolumePathNameW(wide(&path).as_ptr(), volume.as_mut_ptr(), 512) };
        if ok == 0 {
            return DriveKind::Unknown;
        }
        let len = volume.iter().position(|c| *c == 0).unwrap_or(0);
        let root = &volume[..len];
        let mut root_z = root.to_vec();
        root_z.push(0);
        // SAFETY: NUL-terminated volume root.
        match unsafe { GetDriveTypeW(root_z.as_ptr()) } {
            DRIVE_REMOVABLE => return DriveKind::Removable,
            DRIVE_REMOTE => return DriveKind::Network,
            DRIVE_FIXED => {}
            _ => return DriveKind::Unknown,
        }
        // `\\.\E:` for the volume `\\?\E:\`.
        let name = String::from_utf16_lossy(root);
        let name = name.trim_start_matches("\\\\?\\").trim_end_matches('\\');
        let mut device: Vec<u16> = format!("\\\\.\\{name}").encode_utf16().collect();
        device.push(0);
        // SAFETY: NUL-terminated device path; access 0 only queries properties.
        let handle = unsafe {
            CreateFileW(
                device.as_ptr(),
                0,
                FILE_SHARE_READ_WRITE,
                core::ptr::null(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return DriveKind::Unknown;
        }
        let mut desc = [0u8; 1024];
        let bus = query(handle, STORAGE_DEVICE_PROPERTY, &mut desc, 32)
            .then(|| u32::from_le_bytes([desc[28], desc[29], desc[30], desc[31]]));
        let mut seek = [0u8; 16];
        let rotational =
            query(handle, STORAGE_DEVICE_SEEK_PENALTY_PROPERTY, &mut seek, 9).then(|| seek[8] != 0);
        // SAFETY: the handle came from CreateFileW above.
        unsafe { CloseHandle(handle) };
        if bus == Some(BUS_TYPE_USB) {
            DriveKind::Removable
        } else if rotational == Some(true) {
            DriveKind::Rotational
        } else if rotational == Some(false) && bus.is_some_and(|kind| kind != 0) {
            DriveKind::Internal
        } else {
            DriveKind::Unknown
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    pub(super) use super::macos::kind_of;
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod platform {
    use super::DriveKind;
    use std::path::Path;

    pub fn kind_of(_path: &Path) -> DriveKind {
        DriveKind::Unknown
    }
}
