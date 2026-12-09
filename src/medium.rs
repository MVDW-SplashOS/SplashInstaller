//! Which disks the live system runs from: never offered as a target, and
//! refused by the backend.
//!
//! Several independent signals, because any one of them can be missing:
//! - the mounts dracut's dmsquash-live leaves behind (`/run/initramfs/live`
//!   = the ISO file system, `/run/rootfsbase` = the squashfs, a loop device
//!   whose backing file lives on the medium; `isoscan` for ISO-in-a-file),
//!   followed through partitions, device-mapper and loop devices down to
//!   the disk
//! - the `root=live:CDLABEL=...` of the kernel command line, resolved with
//!   blkid: still works with `rd.live.ram` (medium copied to RAM and
//!   unmounted) and catches every disk carrying that label

use crate::sys::Sys;

pub const LIVE: &str = "/run/initramfs/live";
// (not "/": on the live system it is an overlay, and on an installed one
// its disk is not an installation medium, merely in use)
const MOUNTS: [&str; 3] = [LIVE, "/run/initramfs/isoscan", "/run/rootfsbase"];

/// Whole disks (and loop devices) holding the live system, sorted.
pub fn live_disks(sys: &dyn Sys) -> Vec<String> {
    let mut found = Vec::new();
    for mp in MOUNTS {
        if let Some(src) = mount_source(sys, &["-nro", "SOURCE", mp]) {
            resolve(sys, &src, 0, &mut found);
        }
    }
    for dev in cmdline_devices(sys) {
        resolve(sys, &dev, 0, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

/// findmnt's SOURCE, when it is a device ("/dev/sdb1[/subdir]" -> /dev/sdb1)
fn mount_source(sys: &dyn Sys, args: &[&str]) -> Option<String> {
    let out = sys.run("findmnt", args);
    let line = out.stdout.lines().next()?.trim();
    let dev = line.split('[').next().unwrap_or("");
    dev.starts_with("/dev/").then(|| dev.to_string())
}

/// Follow `dev` down to its disks: lsblk --inverse lists the device and
/// everything below it; loop devices continue at their backing file.
fn resolve(sys: &dyn Sys, dev: &str, depth: u32, found: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    let out = sys.run("lsblk", &["-nrpso", "PATH,TYPE", dev]);
    for l in out.stdout.lines() {
        let mut it = l.split_whitespace();
        let (Some(path), Some(ty)) = (it.next(), it.next()) else { continue };
        if ty == "disk" || ty == "loop" {
            found.push(path.to_string());
        }
        if ty == "loop" {
            let name = path.rsplit('/').next().unwrap_or(path);
            if let Some(file) = sys.read(&format!("/sys/block/{name}/loop/backing_file")) {
                if let Some(src) = mount_source(sys, &["-nro", "SOURCE", "-T", file.trim()]) {
                    resolve(sys, &src, depth + 1, found);
                }
            }
        }
    }
}

/// Devices named by `root=live:...` on the kernel command line.
fn cmdline_devices(sys: &dyn Sys) -> Vec<String> {
    let cmdline = sys.read("/proc/cmdline").unwrap_or_default();
    let Some(spec) = cmdline.split_whitespace().rev().find_map(|t| t.strip_prefix("root=live:")) else {
        return Vec::new();
    };
    if spec.starts_with("/dev/") {
        return vec![spec.to_string()];
    }
    let token = match spec.split_once('=') {
        Some(("CDLABEL", v)) => format!("LABEL={v}"),
        Some((k @ ("LABEL" | "UUID" | "PARTUUID" | "PARTLABEL"), v)) => format!("{k}={v}"),
        _ => return Vec::new(),
    };
    sys.run("blkid", &["-o", "device", "-t", &token]).stdout.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{FakeSys, Out};

    #[test]
    fn nothing_live() {
        assert!(live_disks(&FakeSys::new()).is_empty());
    }

    #[test]
    fn usb_stick_partition() {
        // hybrid ISO on a USB stick: dracut mounted its first partition
        let f = FakeSys::new();
        f.on("findmnt -nro SOURCE /run/initramfs/live", Out::ok("/dev/sdb1\n"));
        f.on("findmnt -nro SOURCE /", Out::ok("LiveOS_rootfs\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/sdb1", Out::ok("/dev/sdb1 part\n/dev/sdb disk\n"));
        assert_eq!(live_disks(&f), ["/dev/sdb"]);
    }

    #[test]
    fn squashfs_loop_and_dm() {
        // only the squashfs loop is left (live mount hidden); the medium
        // sits behind device-mapper (Ventoy)
        let f = FakeSys::new();
        f.on("findmnt -nro SOURCE /run/rootfsbase", Out::ok("/dev/loop1\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/loop1", Out::ok("/dev/loop1 loop\n"));
        f.file("/sys/block/loop1/loop/backing_file", "/run/initramfs/isoscan/LiveOS/squashfs.img\n");
        f.on("findmnt -nro SOURCE -T /run/initramfs/isoscan/LiveOS/squashfs.img", Out::ok("/dev/mapper/ventoy[/iso]\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/mapper/ventoy", Out::ok("/dev/mapper/ventoy dm\n/dev/sdc1 part\n/dev/sdc disk\n"));
        assert_eq!(live_disks(&f), ["/dev/loop1", "/dev/sdc"]);
    }

    #[test]
    fn loop_without_backing_or_device() {
        let f = FakeSys::new();
        f.on("findmnt -nro SOURCE /run/rootfsbase", Out::ok("/dev/loop2\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/loop2", Out::ok("/dev/loop2 loop\nbroken\n"));
        f.file("/sys/block/loop2/loop/backing_file", "/tmp/x.img");
        f.on("findmnt -nro SOURCE -T /tmp/x.img", Out::ok("tmpfs\n"));
        assert_eq!(live_disks(&f), ["/dev/loop2"]);
        f.files.borrow_mut().clear();
        assert_eq!(live_disks(&f), ["/dev/loop2"]);
    }

    #[test]
    fn loop_cycle_stops() {
        let f = FakeSys::new();
        f.on("findmnt -nro SOURCE /run/initramfs/live", Out::ok("/dev/loop0"));
        f.on("lsblk -nrpso PATH,TYPE /dev/loop0", Out::ok("/dev/loop0 loop"));
        f.file("/sys/block/loop0/loop/backing_file", "/f");
        f.on("findmnt -nro SOURCE -T /f", Out::ok("/dev/loop0"));
        assert_eq!(live_disks(&f), ["/dev/loop0"]);
        assert_eq!(f.calls.borrow().iter().filter(|c| c.starts_with("lsblk")).count(), 5);
    }

    #[test]
    fn cmdline_label() {
        // copied to RAM: nothing mounted, the label still finds the stick
        let f = FakeSys::new();
        f.file("/proc/cmdline", "BOOT_IMAGE=/boot/vmlinuz root=live:CDLABEL=SPLASHOS_LIVE rd.live.image rd.live.ram=1\n");
        f.on("blkid -o device -t LABEL=SPLASHOS_LIVE", Out::ok("/dev/sdd\n/dev/sdd1\n\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/sdd1", Out::ok("/dev/sdd1 part\n/dev/sdd disk\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/sdd", Out::ok("/dev/sdd disk\n"));
        assert_eq!(live_disks(&f), ["/dev/sdd"]);
    }

    #[test]
    fn cmdline_forms() {
        let f = FakeSys::new();
        for (arg, token) in [("UUID=1234", "UUID=1234"), ("PARTLABEL=x", "PARTLABEL=x"), ("LABEL=L", "LABEL=L"), ("PARTUUID=p", "PARTUUID=p")] {
            f.file("/proc/cmdline", &format!("root=live:{arg}"));
            assert_eq!(cmdline_devices(&f), Vec::<String>::new());
            assert!(f.ran(&format!("blkid -o device -t {token}")));
        }
        f.file("/proc/cmdline", "root=live:/dev/sr0");
        assert_eq!(cmdline_devices(&f), ["/dev/sr0"]);
        f.file("/proc/cmdline", "root=live:WHATEVER");
        assert!(cmdline_devices(&f).is_empty());
        f.file("/proc/cmdline", "root=live:FOO=bar");
        assert!(cmdline_devices(&f).is_empty());
        f.file("/proc/cmdline", "root=UUID=abc");
        assert!(cmdline_devices(&f).is_empty());
    }

    #[test]
    fn empty_findmnt() {
        let f = FakeSys::new();
        f.on("findmnt", Out::ok(""));
        assert!(live_disks(&f).is_empty());
    }
}
