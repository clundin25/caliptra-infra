// Licensed under the Apache-2.0 license

use std::{
    os::unix::prelude::OsStrExt,
    path::{Path, PathBuf},
};

use anyhow::Context;

use crate::UsbPortPath;

fn read_trimmed_sysfs_attr(dir: &Path, attr: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(attr))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Returns the path to the block device connected to a particular USB port.
pub fn find_usb_block_device(usb_path: &UsbPortPath) -> anyhow::Result<PathBuf> {
    find_usb_block_device_in(
        Path::new("/sys/bus/usb/devices"),
        Path::new("/dev"),
        usb_path,
    )
}

pub(crate) fn find_usb_block_device_in(
    sysfs_usb_root: &Path,
    dev_root: &Path,
    usb_path: &UsbPortPath,
) -> anyhow::Result<PathBuf> {
    let iface_prefix = format!("{usb_path}:");
    let path = sysfs_usb_root.join(usb_path.to_string());
    let entries = std::fs::read_dir(&path).with_context(|| {
        format!(
            "USB device sysfs directory {} not found (is the SDWire connected and enumerated?)",
            path.display()
        )
    })?;
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .as_bytes()
            .starts_with(iface_prefix.as_bytes())
        {
            let Ok(iface_dir_iter) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for entry2 in iface_dir_iter {
                let Ok(iface_entry) = entry2 else {
                    continue;
                };
                if !iface_entry.file_name().as_bytes().starts_with(b"host") {
                    continue;
                }
                let Ok(iter3) = std::fs::read_dir(iface_entry.path()) else {
                    continue;
                };
                for entry3 in iter3 {
                    let Ok(entry3) = entry3 else {
                        continue;
                    };
                    if !entry3.file_name().as_bytes().starts_with(b"target") {
                        continue;
                    }
                    let Ok(iter4) = std::fs::read_dir(entry3.path()) else {
                        continue;
                    };
                    for entry4 in iter4 {
                        let Ok(entry4) = entry4 else {
                            continue;
                        };
                        let block_dir = entry4.path().join("block");
                        let Ok(block_devs) = std::fs::read_dir(block_dir) else {
                            continue;
                        };
                        let block_devs: Vec<_> = block_devs.collect();
                        if block_devs.len() != 1 {
                            continue;
                        }
                        let Ok(block_dev_name) = &block_devs[0] else {
                            continue;
                        };
                        let result = dev_root.join(block_dev_name.file_name());
                        println!(
                            "Block device associated with {usb_path} is {}",
                            result.display()
                        );
                        return Ok(result);
                    }
                }
            }
        }
    }

    let vendor = read_trimmed_sysfs_attr(&path, "idVendor");
    let product_id = read_trimmed_sysfs_attr(&path, "idProduct");
    let product_suffix = read_trimmed_sysfs_attr(&path, "product")
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();

    match (vendor.as_deref(), product_id.as_deref()) {
        (Some(vid), Some(pid))
            if vid.eq_ignore_ascii_case("0424") && pid.eq_ignore_ascii_case("2df0") =>
        {
            anyhow::bail!(
                "No block device found at USB path {usb_path} (found 0424:2df0{product_suffix} — SDWire USB2640 is stuck in DFU mode; unplug and replug the SDWire USB-C cable to cold power-cycle it)"
            );
        }
        (Some(vid), Some(pid)) => {
            anyhow::bail!(
                "No block device found at USB path {usb_path} (found USB device {vid}:{pid}{product_suffix}, but no SCSI block device is attached)"
            );
        }
        _ => {
            anyhow::bail!("No block device found at USB path {usb_path}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        str::FromStr,
        sync::atomic::{AtomicU64, Ordering},
    };

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(prefix: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "caliptra_fpga_boss_{prefix}_{}_{}",
                std::process::id(),
                seq
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self { path: dir }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn test_find_usb_block_device_happy_path() {
        let tmp = TempTestDir::new("happy");
        let sysfs_root = tmp.path.join("sysfs");
        let dev_root = tmp.path.join("dev");
        let usb_path = UsbPortPath::from_str("1-1.1.1.1").unwrap();

        let block_dir = sysfs_root
            .join(usb_path.to_string())
            .join("1-1.1.1.1:1.0/host0/target0:0:0/0:0:0:0/block/sdd");
        std::fs::create_dir_all(&block_dir).unwrap();
        std::fs::create_dir_all(&dev_root).unwrap();

        let got = find_usb_block_device_in(&sysfs_root, &dev_root, &usb_path).unwrap();
        assert_eq!(got, dev_root.join("sdd"));
    }

    #[test]
    fn test_find_usb_block_device_dfu_error() {
        let tmp = TempTestDir::new("dfu");
        let sysfs_root = tmp.path.join("sysfs");
        let dev_root = tmp.path.join("dev");
        let usb_path = UsbPortPath::from_str("1-1.2.1.1").unwrap();

        let usb_dir = sysfs_root.join(usb_path.to_string());
        std::fs::create_dir_all(&usb_dir).unwrap();
        std::fs::write(usb_dir.join("idVendor"), "0424\n").unwrap();
        std::fs::write(usb_dir.join("idProduct"), "2df0\n").unwrap();
        std::fs::write(usb_dir.join("product"), "Fast Boot\n").unwrap();

        let err = find_usb_block_device_in(&sysfs_root, &dev_root, &usb_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("0424:2df0 (Fast Boot)"), "msg={msg}");
        assert!(msg.contains("DFU mode"), "msg={msg}");
        assert!(msg.contains("unplug and replug"), "msg={msg}");
    }

    #[test]
    fn test_find_usb_block_device_missing_block_on_usb2640() {
        let tmp = TempTestDir::new("noblock");
        let sysfs_root = tmp.path.join("sysfs");
        let dev_root = tmp.path.join("dev");
        let usb_path = UsbPortPath::from_str("1-1.2.1.1").unwrap();

        let usb_dir = sysfs_root.join(usb_path.to_string());
        std::fs::create_dir_all(usb_dir.join("1-1.2.1.1:1.0")).unwrap();
        std::fs::write(usb_dir.join("idVendor"), "0424\n").unwrap();
        std::fs::write(usb_dir.join("idProduct"), "4050\n").unwrap();
        std::fs::write(usb_dir.join("product"), "Ultra Fast Media Reader\n").unwrap();

        let err = find_usb_block_device_in(&sysfs_root, &dev_root, &usb_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("0424:4050 (Ultra Fast Media Reader)"),
            "msg={msg}"
        );
        assert!(
            msg.contains("no SCSI block device is attached"),
            "msg={msg}"
        );
    }

    #[test]
    fn test_find_usb_block_device_missing_sysfs_dir() {
        let tmp = TempTestDir::new("missing");
        let sysfs_root = tmp.path.join("sysfs");
        let dev_root = tmp.path.join("dev");
        let usb_path = UsbPortPath::from_str("1-1.2.1.1").unwrap();

        let err = find_usb_block_device_in(&sysfs_root, &dev_root, &usb_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not found"), "msg={msg}");
        assert!(
            msg.contains("is the SDWire connected and enumerated?"),
            "msg={msg}"
        );
    }
}
