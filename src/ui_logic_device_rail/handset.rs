//! A phone's own storage holds its modem's firmware and calibration beside the system. Writing to one of
//! those can end its calls for good, so there only what can be pulled out is offered.
use super::{Group, Kind, RailEntry};
use std::path::Path;
use std::sync::OnceLock;

/// Whether this machine is a phone; it cannot become one while Flea runs.
pub fn here() -> bool {
    static HERE: OnceLock<bool> = OnceLock::new();
    *HERE.get_or_init(|| is_handset(Path::new("/")))
}

/// Android's verified boot partition is on every such phone whatever system it runs now, and on no
/// computer. The device tree and machine-info name the chassis where someone filled them in.
fn is_handset(root: &Path) -> bool {
    let named = |path: &str, line: &str| {
        std::fs::read_to_string(root.join(path)).is_ok_and(|text| {
            text.split(['\0', '\n']).any(|entry| entry.trim().replace('"', "") == line)
        })
    };
    ["vbmeta", "vbmeta_a"].iter().any(|part| root.join("dev/disk/by-partlabel").join(part).symlink_metadata().is_ok())
        || named("proc/device-tree/chassis-type", "handset")
        || named("etc/machine-info", "CHASSIS=handset")
}

/// What a phone's rail may offer of one row. The system's own row opens / and mounts nothing.
pub(super) fn offers(entry: &RailEntry) -> bool {
    let under = |dir: &str| entry.path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    entry.group != Group::Device
        || entry.kind != Kind::Volume
        || entry.removable
        // A disk image the owner opened.
        || (entry.origin.is_loop() && (under("/run/media") || under("/media")))
}

#[cfg(test)]
mod tests {
    use super::is_handset;
    use crate::ui_logic_device_rail::devices::parse_devices_on;

    /// The partitions a Pixel 6 Pro lists, with a stick in it and one partition someone already mounted.
    const PIXEL: &str = r#"{"blockdevices":[
        {"name":"sda","path":"/dev/sda","type":"disk","rm":false,"children":[
            {"name":"sda5","path":"/dev/sda5","type":"part","fstype":"ext4","rm":false},
            {"name":"sda8","path":"/dev/sda8","type":"part","fstype":"ext4","rm":false,"mountpoints":["/run/media/me/efs"]},
            {"name":"sda9","path":"/dev/sda9","type":"part","fstype":"crypto_LUKS","rm":false},
            {"name":"sda12","path":"/dev/sda12","type":"part","fstype":"ext4","label":"PIXELMODEM","rm":false},
            {"name":"sda27","path":"/dev/sda27","type":"part","fstype":"ext4","label":"system","rm":false,"mountpoints":["/"]}]},
        {"name":"sdb","path":"/dev/sdb","type":"disk","rm":true,"tran":"usb","children":[
            {"name":"sdb1","path":"/dev/sdb1","type":"part","fstype":"vfat","label":"Stick","rm":true}]}]}"#;

    fn devices(handset: bool) -> Vec<String> {
        parse_devices_on(handset, PIXEL, true).into_iter().map(|row| row.device).collect()
    }

    #[test]
    fn a_phone_offers_no_partition_of_its_own() {
        assert_eq!(devices(true), ["/dev/sda", "/dev/sdb1"]);
    }

    #[test]
    fn a_computer_lists_them_as_before() {
        let all = ["/dev/sda", "/dev/sda5", "/dev/sda8", "/dev/sda9", "/dev/sda12", "/dev/sdb1"];
        assert_eq!(devices(false), all);
    }

    #[test]
    fn a_phone_is_known_by_its_partitions_or_its_chassis() {
        let root = std::env::temp_dir().join(format!("flea-handset-{}", std::process::id()));
        let put = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        put("dev/disk/by-partlabel/EFI", "");
        put("proc/device-tree/chassis-type", "laptop\0");
        put("etc/machine-info", "PRETTY_HOSTNAME=\"handset\"\n");
        assert!(!is_handset(&root));
        for (path, text) in [
            ("dev/disk/by-partlabel/vbmeta_a", ""),
            ("proc/device-tree/chassis-type", "handset\0"),
            ("etc/machine-info", "CHASSIS=\"handset\"\n"),
        ] {
            let before = std::fs::read_to_string(root.join(path)).ok();
            put(path, text);
            assert!(is_handset(&root), "{path}");
            match before {
                Some(before) => put(path, &before),
                None => std::fs::remove_file(root.join(path)).unwrap(),
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
