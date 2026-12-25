//! macOS drive classification: `statfs` for the mount, then the IOKit registry for the disk.
//!
//! [`classify`] and [`bsd_candidates`] are plain logic over facts the OS reported, so they are
//! unit-tested on every platform. Only [`kind_of`] calls into the OS.

use super::DriveKind;

/// What `statfs` and IOKit reported about the volume that holds a path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct VolumeFacts {
    /// `MNT_LOCAL` is set on the mount.
    pub local: bool,
    /// `f_fstypename`, e.g. `apfs`, `smbfs`.
    pub fs_type: String,
    /// The disk behind the mount, when it is a `/dev/disk…` device that IOKit knows.
    pub device: Option<DeviceFacts>,
}

/// IOKit properties of a volume's media and the storage device beneath it. Each one is the
/// nearest value found walking from the volume's `IOMedia` up through its parents, so an APFS
/// volume reports the physical disk under its container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DeviceFacts {
    /// `IOMedia` `Removable`.
    pub removable: Option<bool>,
    /// `IOMedia` `Ejectable`.
    pub ejectable: Option<bool>,
    /// `Protocol Characteristics` → `Physical Interconnect` (`Apple Fabric`, `PCI-Express`,
    /// `SATA`, `USB`, `FireWire`, `Secure Digital`, `Virtual Interface`, …). A Thunderbolt disk
    /// reports `PCI-Express`.
    pub interconnect: Option<String>,
    /// `Protocol Characteristics` → `Physical Interconnect Location` (`Internal`, `External`,
    /// `Internal/External`, `File` for disk images, `RAM` for RAM disks).
    pub location: Option<String>,
    /// `Device Characteristics` → `Medium Type` (`Solid State`, `Rotational`).
    pub medium: Option<String>,
}

const NETWORK_FS: &[&str] = &["smbfs", "nfs", "afpfs", "webdav", "cifs", "ftp"];

/// Same precedence as the Linux and Windows probes: network, then removable, then spinning,
/// then internal solid-state; anything else stays [`DriveKind::Unknown`].
pub(super) fn classify(facts: &VolumeFacts) -> DriveKind {
    // An automount trigger (e.g. `/System/Volumes/Data/home`) is never `MNT_LOCAL`, but what
    // gets mounted on it is a separate mount with its own type.
    if facts.fs_type == "autofs" {
        return DriveKind::Unknown;
    }
    if !facts.local || NETWORK_FS.contains(&facts.fs_type.as_str()) {
        return DriveKind::Network;
    }
    let Some(device) = &facts.device else {
        return DriveKind::Unknown;
    };
    let is = |value: &Option<String>, want: &str| value.as_deref() == Some(want);
    // A mounted disk image is only as fast or as safe as the disk its file sits on.
    if is(&device.location, "File")
        || is(&device.location, "RAM")
        || is(&device.interconnect, "Virtual Interface")
    {
        return DriveKind::Unknown;
    }
    // USB and Thunderbolt (`PCI-Express`) enclosures report an external location; SD cards
    // report an internal location but removable media.
    if device.removable == Some(true)
        || device.ejectable == Some(true)
        || is(&device.location, "External")
        || is(&device.interconnect, "USB")
        || is(&device.interconnect, "FireWire")
    {
        return DriveKind::Removable;
    }
    if is(&device.medium, "Rotational") {
        return DriveKind::Rotational;
    }
    if is(&device.location, "Internal") && is(&device.medium, "Solid State") {
        return DriveKind::Internal;
    }
    DriveKind::Unknown
}

/// BSD names to look up in IOKit for a mount source, most specific first: `/dev/disk3s1s1`
/// (a sealed system snapshot) → `disk3s1s1`, `disk3s1`, `disk3`. Mount sources that are not
/// `/dev/disk…` devices (autofs maps, `devfs`, network shares) give none.
pub(super) fn bsd_candidates(mount_from: &str) -> Vec<String> {
    let Some(name) = mount_from.strip_prefix("/dev/") else {
        return Vec::new();
    };
    let name = name.strip_prefix('r').unwrap_or(name);
    let Some(rest) = name.strip_prefix("disk") else {
        return Vec::new();
    };
    let parts: Vec<&str> = rest.split('s').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Vec::new();
    }
    (1..=parts.len())
        .rev()
        .map(|n| format!("disk{}", parts[..n].join("s")))
        .collect()
}

#[cfg(target_os = "macos")]
pub(super) fn kind_of(path: &std::path::Path) -> DriveKind {
    match sys::volume_facts(path) {
        Some(facts) => classify(&facts),
        None => DriveKind::Unknown,
    }
}

#[cfg(target_os = "macos")]
mod sys {
    //! The FFI: `statfs(2)` from libc, plus a few IOKit and CoreFoundation calls declared here
    //! (signatures from `IOKitLib.h` and `CoreFoundation.h`).

    use super::{DeviceFacts, VolumeFacts, bsd_candidates};
    use core::ffi::{c_char, c_ulong, c_void};
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    type CFTypeRef = *const c_void;
    type CFTypeID = c_ulong;
    type IoObject = u32;

    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
    const MAIN_PORT_DEFAULT: u32 = 0; // kIOMainPortDefault (MACH_PORT_NULL)
    const ITERATE_RECURSIVELY_THROUGH_PARENTS: u32 = 0x1 | 0x2;
    const SERVICE_PLANE: &CStr = c"IOService";

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFTypeRef;
        fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFStringGetTypeID() -> CFTypeID;
        fn CFBooleanGetTypeID() -> CFTypeID;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFDictionaryGetTypeID() -> CFTypeID;
        fn CFDictionaryGetValue(dict: CFTypeRef, key: *const c_void) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOBSDNameMatching(main_port: u32, options: u32, bsd_name: *const c_char) -> CFTypeRef;
        fn IOServiceGetMatchingService(main_port: u32, matching: CFTypeRef) -> IoObject;
        fn IORegistryEntrySearchCFProperty(
            entry: IoObject,
            plane: *const c_char,
            key: CFTypeRef,
            allocator: CFTypeRef,
            options: u32,
        ) -> CFTypeRef;
        fn IOObjectRelease(object: IoObject) -> i32;
    }

    /// An owned (+1) CoreFoundation reference, released on drop.
    struct Owned(CFTypeRef);

    impl Owned {
        fn new(cf: CFTypeRef) -> Option<Self> {
            (!cf.is_null()).then_some(Self(cf))
        }

        fn string(s: &CStr) -> Option<Self> {
            // SAFETY: NUL-terminated input; the result is +1 and owned by `Owned`.
            Self::new(unsafe { CFStringCreateWithCString(core::ptr::null(), s.as_ptr(), UTF8) })
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a non-null +1 reference this value owns.
            unsafe { CFRelease(self.0) }
        }
    }

    /// An IOKit service handle, released on drop.
    struct Service(IoObject);

    impl Drop for Service {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from `IOServiceGetMatchingService` and is non-zero.
            unsafe { IOObjectRelease(self.0) };
        }
    }

    fn type_is(cf: CFTypeRef, id: CFTypeID) -> bool {
        // SAFETY: `cf` is a valid, non-null CF object.
        !cf.is_null() && unsafe { CFGetTypeID(cf) } == id
    }

    /// Copies a CFString (borrowed) into a Rust string.
    fn to_string(cf: CFTypeRef) -> Option<String> {
        // SAFETY: type ids are plain queries.
        if !type_is(cf, unsafe { CFStringGetTypeID() }) {
            return None;
        }
        let mut buf = [0 as c_char; 256];
        // SAFETY: `cf` is a CFString; the buffer length is passed.
        let ok = unsafe { CFStringGetCString(cf, buf.as_mut_ptr(), buf.len() as isize, UTF8) };
        if ok == 0 {
            return None;
        }
        // SAFETY: on success the buffer holds a NUL-terminated string.
        let s = unsafe { CStr::from_ptr(buf.as_ptr()) };
        Some(s.to_string_lossy().into_owned())
    }

    fn to_bool(cf: CFTypeRef) -> Option<bool> {
        // SAFETY: type ids are plain queries; `cf` is a CFBoolean when the check passes.
        type_is(cf, unsafe { CFBooleanGetTypeID() }).then(|| unsafe { CFBooleanGetValue(cf) } != 0)
    }

    /// The nearest value of `key` on `service` or any of its ancestors in the IOService plane.
    fn search(service: &Service, key: &CStr) -> Option<Owned> {
        let key = Owned::string(key)?;
        // SAFETY: valid service and CFString key; the result is +1 (CF_RETURNS_RETAINED).
        Owned::new(unsafe {
            IORegistryEntrySearchCFProperty(
                service.0,
                SERVICE_PLANE.as_ptr(),
                key.0,
                core::ptr::null(),
                ITERATE_RECURSIVELY_THROUGH_PARENTS,
            )
        })
    }

    /// A string entry of a characteristics dictionary (borrowed from `dict`).
    fn dict_string(dict: &Owned, key: &CStr) -> Option<String> {
        // SAFETY: type ids are plain queries.
        if !type_is(dict.0, unsafe { CFDictionaryGetTypeID() }) {
            return None;
        }
        let key = Owned::string(key)?;
        // SAFETY: `dict.0` is a CFDictionary; the value is borrowed (Get rule) while `dict` lives.
        to_string(unsafe { CFDictionaryGetValue(dict.0, key.0) })
    }

    fn service_for(bsd_name: &str) -> Option<Service> {
        let name = CString::new(bsd_name).ok()?;
        // SAFETY: NUL-terminated name; the dictionary is +1 and consumed by the next call.
        let matching = unsafe { IOBSDNameMatching(MAIN_PORT_DEFAULT, 0, name.as_ptr()) };
        if matching.is_null() {
            return None;
        }
        // SAFETY: `matching` is a valid matching dictionary, consumed here (CF_RELEASES_ARGUMENT).
        let service = unsafe { IOServiceGetMatchingService(MAIN_PORT_DEFAULT, matching) };
        (service != 0).then_some(Service(service))
    }

    fn device_facts(service: &Service) -> DeviceFacts {
        let protocol = search(service, c"Protocol Characteristics");
        let device = search(service, c"Device Characteristics");
        DeviceFacts {
            removable: search(service, c"Removable").and_then(|v| to_bool(v.0)),
            ejectable: search(service, c"Ejectable").and_then(|v| to_bool(v.0)),
            interconnect: protocol
                .as_ref()
                .and_then(|d| dict_string(d, c"Physical Interconnect")),
            location: protocol
                .as_ref()
                .and_then(|d| dict_string(d, c"Physical Interconnect Location")),
            medium: device.as_ref().and_then(|d| dict_string(d, c"Medium Type")),
        }
    }

    fn c_chars(field: &[c_char]) -> String {
        let bytes: Vec<u8> = field
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(super) fn volume_facts(path: &Path) -> Option<VolumeFacts> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `statfs` is plain data; zeroed is a valid initial value.
        let mut st: libc::statfs = unsafe { core::mem::zeroed() };
        // SAFETY: NUL-terminated path and a valid out-pointer.
        if unsafe { libc::statfs(path.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let local = st.f_flags & libc::MNT_LOCAL as u32 != 0;
        let fs_type = c_chars(&st.f_fstypename);
        let device = bsd_candidates(&c_chars(&st.f_mntfromname))
            .iter()
            .find_map(|name| service_for(name))
            .map(|service| device_facts(&service));
        Some(VolumeFacts {
            local,
            fs_type,
            device,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(location: &str, interconnect: &str, medium: Option<&str>) -> VolumeFacts {
        VolumeFacts {
            local: true,
            fs_type: "apfs".into(),
            device: Some(DeviceFacts {
                removable: Some(false),
                ejectable: Some(false),
                interconnect: Some(interconnect.into()),
                location: Some(location.into()),
                medium: medium.map(Into::into),
            }),
        }
    }

    #[test]
    fn apple_silicon_and_intel_internal_ssds_are_internal() {
        let fabric = disk("Internal", "Apple Fabric", Some("Solid State"));
        assert_eq!(classify(&fabric), DriveKind::Internal);
        let nvme = disk("Internal", "PCI-Express", Some("Solid State"));
        assert_eq!(classify(&nvme), DriveKind::Internal);
        let sata = disk("Internal", "SATA", Some("Solid State"));
        assert_eq!(classify(&sata), DriveKind::Internal);
    }

    #[test]
    fn internal_spinning_disks_are_rotational() {
        let hdd = disk("Internal", "SATA", Some("Rotational"));
        assert_eq!(classify(&hdd), DriveKind::Rotational);
    }

    #[test]
    fn external_usb_and_thunderbolt_disks_are_removable() {
        for facts in [
            disk("External", "USB", Some("Solid State")),
            disk("External", "USB", Some("Rotational")),
            disk("External", "PCI-Express", Some("Solid State")),
            disk("External", "FireWire", None),
            // An enclosure that reports no location but a USB bus.
            disk("", "USB", None),
        ] {
            assert_eq!(classify(&facts), DriveKind::Removable, "{facts:?}");
        }
    }

    #[test]
    fn removable_or_ejectable_media_win_over_an_internal_location() {
        let mut sd = disk("Internal", "Secure Digital", None);
        sd.device.as_mut().unwrap().removable = Some(true);
        assert_eq!(classify(&sd), DriveKind::Removable);
        let mut ejectable = disk("Internal", "SATA", Some("Solid State"));
        ejectable.device.as_mut().unwrap().ejectable = Some(true);
        assert_eq!(classify(&ejectable), DriveKind::Removable);
    }

    #[test]
    fn network_mounts_are_network_whatever_the_device() {
        for fs_type in ["smbfs", "nfs", "afpfs", "webdav"] {
            let facts = VolumeFacts {
                local: true,
                fs_type: fs_type.into(),
                device: None,
            };
            assert_eq!(classify(&facts), DriveKind::Network, "{fs_type}");
        }
        let not_local = VolumeFacts {
            local: false,
            fs_type: "macfuse".into(),
            device: None,
        };
        assert_eq!(classify(&not_local), DriveKind::Network);
    }

    #[test]
    fn an_unmounted_automount_trigger_is_not_a_network_share() {
        let autofs = VolumeFacts {
            local: false,
            fs_type: "autofs".into(),
            device: None,
        };
        assert_eq!(classify(&autofs), DriveKind::Unknown);
    }

    #[test]
    fn disk_images_and_missing_facts_stay_unknown() {
        let mut image = disk("File", "Virtual Interface", None);
        image.device.as_mut().unwrap().ejectable = Some(true);
        assert_eq!(classify(&image), DriveKind::Unknown);
        let no_device = VolumeFacts {
            local: true,
            fs_type: "apfs".into(),
            device: None,
        };
        assert_eq!(classify(&no_device), DriveKind::Unknown);
        assert_eq!(
            classify(&VolumeFacts {
                local: true,
                ..Default::default()
            }),
            DriveKind::Unknown
        );
        let mut ram = disk("RAM", "Virtual Interface", None);
        ram.device.as_mut().unwrap().interconnect = None;
        assert_eq!(classify(&ram), DriveKind::Unknown);
        // A port that may be either side is not known to be internal.
        let either = disk("Internal/External", "SATA", Some("Solid State"));
        assert_eq!(classify(&either), DriveKind::Unknown);
        // Internal but no medium type: not enough to call it a solid-state disk.
        assert_eq!(
            classify(&disk("Internal", "SATA", None)),
            DriveKind::Unknown
        );
        let empty = VolumeFacts {
            local: true,
            fs_type: "apfs".into(),
            device: Some(DeviceFacts::default()),
        };
        assert_eq!(classify(&empty), DriveKind::Unknown);
    }

    #[test]
    fn bsd_candidates_walk_from_snapshot_to_whole_disk() {
        assert_eq!(
            bsd_candidates("/dev/disk3s1s1"),
            ["disk3s1s1", "disk3s1", "disk3"]
        );
        assert_eq!(bsd_candidates("/dev/disk3s5"), ["disk3s5", "disk3"]);
        assert_eq!(bsd_candidates("/dev/disk12"), ["disk12"]);
        assert_eq!(bsd_candidates("/dev/rdisk4s2"), ["disk4s2", "disk4"]);
        for source in [
            "map auto_home",
            "devfs",
            "//user@server/share",
            "server:/export",
            "/dev/disk",
            "/dev/disks1",
            "/dev/disk3s",
            "/dev/diskXs1",
            "devices",
        ] {
            assert!(bsd_candidates(source).is_empty(), "{source}");
        }
    }
}
