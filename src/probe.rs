//! Disk discovery: which disks exist, what is on them, and whether SplashOS
//! fits by erasing them or into their free space. The size rules are
//! [`crate::layout`]'s, the same ones the backend enforces.

use crate::layout::{self, is_esp, num, text, Table};
use crate::medium;
use crate::sys::Sys;
use crate::units::{disk_size, human};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct Disk {
    pub path: String,
    pub model: String,
    pub size: u64,
    pub transport: String,
    pub removable: bool,
    pub gpt: bool,
    /// partition count
    pub partitions: usize,
    /// what is on the disk ("Windows", "Linux", ...)
    pub contents: Vec<String>,
    pub has_esp: bool,
    /// largest unpartitioned region (1 MiB aligned): start sector, sectors
    pub free: Option<(u64, u64)>,
    /// logical sector size
    pub sector: u64,
    /// the live system runs from it
    pub live: bool,
    /// something on it is mounted (swap aside: the backend turns that off)
    pub in_use: bool,
}

impl Disk {
    pub fn free_bytes(&self) -> u64 {
        self.free.map(|(_, n)| n * self.sector).unwrap_or(0)
    }

    pub fn free_needed(&self) -> u64 {
        layout::free_needed(self.has_esp)
    }

    /// Why this disk cannot be used at all, if it cannot.
    pub fn unusable(&self) -> Option<String> {
        if self.live {
            Some("This is the installation medium".into())
        } else if self.in_use {
            Some("In use by the running system".into())
        } else if self.size < layout::wipe_needed() {
            Some(format!("Too small: SplashOS needs {}", human(layout::wipe_needed())))
        } else {
            None
        }
    }

    /// Why "install alongside" is not possible on this disk, if it is not.
    pub fn free_unavailable(&self) -> Option<String> {
        if self.partitions == 0 {
            Some("The disk is empty".into())
        } else if !self.gpt {
            Some("The disk uses an MBR partition table; installing alongside needs GPT (UEFI)".into())
        } else if self.free_bytes() < self.free_needed() {
            Some(format!(
                "{} free, {} needed - shrink a partition first (e.g. in Windows Disk Management)",
                human(self.free_bytes()),
                human(self.free_needed())
            ))
        } else {
            None
        }
    }

    pub fn title(&self) -> String {
        if self.model.is_empty() {
            self.path.clone()
        } else {
            self.model.clone()
        }
    }

    pub fn icon(&self) -> &'static str {
        if self.removable || self.transport == "usb" {
            "media-removable-symbolic"
        } else {
            "drive-harddisk-symbolic"
        }
    }

    /// "Windows, Linux" / "3 partitions" / "Empty"
    pub fn summary(&self) -> String {
        if self.partitions == 0 {
            "Empty".into()
        } else if self.contents.is_empty() {
            format!("{} partition{}", self.partitions, if self.partitions == 1 { "" } else { "s" })
        } else {
            self.contents.join(", ")
        }
    }

    /// "477 GiB (512 GB)  ·  NVME  ·  /dev/nvme0n1  ·  Windows"
    pub fn subtitle(&self) -> String {
        let mut d = vec![disk_size(self.size)];
        if !self.transport.is_empty() {
            d.push(self.transport.to_uppercase());
        }
        d.push(self.path.clone());
        d.push(self.summary());
        d.join("  ·  ")
    }
}

fn flag(v: &Value, k: &str) -> bool {
    match v.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "1",
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        _ => false,
    }
}

fn children(v: &Value) -> Vec<Value> {
    v.get("children").and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Mounted anywhere below (partitions, LUKS, LVM), swap aside.
fn mounted(v: &Value) -> bool {
    let own = v
        .get("mountpoints")
        .and_then(Value::as_array)
        .is_some_and(|m| m.iter().filter_map(Value::as_str).any(|x| !x.is_empty() && x != "[SWAP]"));
    own || children(v).iter().any(mounted)
}

fn describe(p: &Value, out: &mut Vec<String>) {
    let label = format!("{} {}", text(p, "label"), text(p, "partlabel")).to_lowercase();
    let what = match text(p, "fstype").as_str() {
        "ntfs" if !label.contains("recovery") => Some("Windows"),
        "ext4" | "btrfs" | "bcachefs" | "xfs" | "f2fs" if label.contains("splash") => Some("SplashOS"),
        "ext4" | "btrfs" | "bcachefs" | "xfs" | "f2fs" => Some("Linux"),
        "crypto_LUKS" => Some("Encrypted"),
        "LVM2_member" => Some("Linux (LVM)"),
        "apfs" | "hfsplus" => Some("macOS"),
        "exfat" | "vfat" if !is_esp(&text(p, "parttype")) => Some("Files"),
        _ => None,
    };
    if let Some(w) = what {
        if !out.iter().any(|x| x == w) {
            out.push(w.into());
        }
    }
}

/// Not installation targets even though lsblk calls them disks.
fn ignored(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.starts_with("zram") || name.starts_with("sr") || name.ends_with("rpmb") || (name.starts_with("mmcblk") && name.contains("boot"))
}

pub fn disks(sys: &dyn Sys) -> Vec<Disk> {
    let show_loop = sys.env("SPLASH_INSTALLER_SHOW_LOOP").is_some();
    // NAME makes lsblk print the tree (children); without it the list is flat
    let out = sys.run(
        "lsblk",
        &["-J", "-b", "-p", "-o", "NAME,PATH,SIZE,TYPE,MODEL,TRAN,RM,RO,LOG-SEC,PTTYPE,PARTTYPE,FSTYPE,LABEL,PARTLABEL,MOUNTPOINTS"],
    );
    let Ok(v) = serde_json::from_str::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let live = medium::live_disks(sys);
    let mut list = Vec::new();
    for d in v["blockdevices"].as_array().cloned().unwrap_or_default() {
        let ty = text(&d, "type");
        let path = text(&d, "path");
        if !(ty == "disk" || (show_loop && ty == "loop")) || flag(&d, "ro") || num(&d, "size") == 0 || ignored(&path) {
            continue;
        }
        let parts = children(&d);
        let mut contents = Vec::new();
        let mut stack = parts.clone();
        while let Some(p) = stack.pop() {
            describe(&p, &mut contents);
            stack.extend(children(&p));
        }
        contents.sort();
        let gpt = text(&d, "pttype") == "gpt";
        let sector = num(&d, "log-sec").max(512);
        let free = if parts.is_empty() || !gpt {
            None
        } else {
            Table::parse(&sys.run("sfdisk", &["-J", &path]).stdout).and_then(|t| t.largest_free())
        };
        list.push(Disk {
            live: live.contains(&path),
            in_use: mounted(&d),
            model: text(&d, "model"),
            size: num(&d, "size"),
            transport: text(&d, "tran"),
            removable: flag(&d, "rm"),
            gpt,
            partitions: parts.len(),
            has_esp: parts.iter().any(|p| is_esp(&text(p, "parttype"))),
            contents,
            free,
            sector,
            path,
        });
    }
    list
}

/// `splash-installer --probe`: what the installer sees, for bug reports.
pub fn report(sys: &dyn Sys) -> String {
    let mut out = String::new();
    for d in disks(sys) {
        out.push_str(&format!("{}  {}\n  {}\n", d.path, d.title(), d.subtitle()));
        match d.unusable() {
            Some(why) => out.push_str(&format!("  not usable: {why}\n")),
            None => {
                out.push_str("  erase: yes\n");
                match d.free_unavailable() {
                    Some(why) => out.push_str(&format!("  alongside: no - {why}\n")),
                    None => out.push_str(&format!("  alongside: yes, {} free\n", human(d.free_bytes()))),
                }
            }
        }
    }
    let medium = medium::live_disks(sys);
    out.push_str(&format!("installation medium: {}\n", if medium.is_empty() { "-".to_string() } else { medium.join(", ") }));
    for f in crate::fs::Filesystem::ALL {
        out.push_str(&format!("{}: {}\n", f.name(), f.unavailable(sys).unwrap_or_else(|| "available".into())));
    }
    out.push_str(&format!("UEFI: {}\n", ["no", "yes"][uefi(sys) as usize]));
    out
}

pub fn uefi(sys: &dyn Sys) -> bool {
    sys.exists("/sys/firmware/efi") || sys.env("SPLASH_INSTALLER_NO_NVRAM").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{FakeSys, Out};
    use crate::units::GIB;

    pub const LSBLK: &str = r#"{"blockdevices": [
      {"name": "/dev/nvme0n1", "path": "/dev/nvme0n1", "size": 512110190592, "type": "disk", "model": "Samsung SSD 980 PRO 512GB ",
       "tran": "nvme", "rm": false, "ro": false, "log-sec": 512, "pttype": "gpt", "mountpoints": [null], "children": [
         {"path": "/dev/nvme0n1p1", "size": 104857600, "type": "part", "parttype": "c12a7328-f81f-11d2-ba4b-00a0c93ec93b", "fstype": "vfat", "mountpoints": [null]},
         {"path": "/dev/nvme0n1p2", "type": "part", "parttype": "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", "fstype": "ntfs", "label": "Windows", "mountpoints": []},
         {"path": "/dev/nvme0n1p3", "type": "part", "fstype": "ntfs", "label": "Recovery", "mountpoints": []},
         {"path": "/dev/nvme0n1p6", "type": "part", "fstype": "ntfs", "label": "Data", "mountpoints": []},
         {"path": "/dev/nvme0n1p4", "type": "part", "fstype": "crypto_LUKS", "mountpoints": [], "children": [
            {"path": "/dev/mapper/home", "type": "crypt", "fstype": "btrfs", "mountpoints": []}]},
         {"path": "/dev/nvme0n1p5", "type": "part", "fstype": "swap", "mountpoints": ["[SWAP]"]}]},
      {"name": "/dev/sda", "path": "/dev/sda", "size": "2000398934016", "type": "disk", "model": null, "tran": "sata", "rm": "0",
       "ro": "0", "log-sec": 4096, "pttype": "dos", "children": [
         {"path": "/dev/sda1", "type": "part", "fstype": "ext4", "partlabel": "SplashOS", "mountpoints": []},
         {"path": "/dev/sda2", "type": "part", "fstype": "exfat", "mountpoints": []},
         {"path": "/dev/sda3", "type": "part", "fstype": "apfs"},
         {"path": "/dev/sda5", "type": "part", "fstype": "bcachefs", "label": "splashos-data"},
         {"path": "/dev/sda6", "type": "part", "fstype": "f2fs"},
         {"path": "/dev/sda4", "type": "part", "fstype": "LVM2_member", "children": [
            {"path": "/dev/mapper/vg-root", "type": "lvm", "fstype": "xfs", "mountpoints": ["/mnt"]}]}]},
      {"name": "/dev/sdb", "path": "/dev/sdb", "size": 30752000000, "type": "disk", "model": "SanDisk", "tran": "usb", "rm": true,
       "pttype": "gpt", "fstype": "iso9660", "label": "SPLASHOS_LIVE", "mountpoints": [], "children": [
         {"path": "/dev/sdb1", "type": "part", "fstype": "iso9660", "mountpoints": ["/run/initramfs/live"]},
         {"path": "/dev/sdb2", "type": "part", "parttype": "C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "fstype": "vfat"}]},
      {"name": "/dev/sdc", "path": "/dev/sdc", "size": 64023257088, "type": "disk", "model": "Card", "tran": "usb", "rm": 1, "pttype": "gpt",
       "children": [{"path": "/dev/sdc1", "type": "part", "fstype": null}]},
      {"name": "/dev/vda", "path": "/dev/vda", "size": 137438953472, "type": "disk", "tran": "virtio", "log-sec": 512},
      {"name": "/dev/vdb", "path": "/dev/vdb", "size": 10737418240, "type": "disk", "tran": "virtio"},
      {"name": "/dev/mmcblk0boot0", "path": "/dev/mmcblk0boot0", "size": 4194304, "type": "disk"},
      {"name": "/dev/mmcblk0rpmb", "path": "/dev/mmcblk0rpmb", "size": 4194304, "type": "disk"},
      {"name": "/dev/zram0", "path": "/dev/zram0", "size": 8589934592, "type": "disk"},
      {"name": "/dev/sr0", "path": "/dev/sr0", "size": 1073741824, "type": "rom"},
      {"name": "/dev/sde", "path": "/dev/sde", "size": 0, "type": "disk"},
      {"name": "/dev/sdf", "path": "/dev/sdf", "size": 64023257088, "type": "disk", "ro": true},
      {"name": "/dev/loop0", "path": "/dev/loop0", "size": 64023257088, "type": "loop"}
    ]}"#;

    const NVME_TABLE: &str = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 1000215182, "sectorsize": 512, "partitions": [
        {"node": "/dev/nvme0n1p1", "start": 2048, "size": 204800},
        {"node": "/dev/nvme0n1p2", "start": 206848, "size": 400000000}]}}"#;

    fn fake() -> FakeSys {
        let f = FakeSys::new();
        f.on("lsblk -J", Out::ok(LSBLK));
        f.on("sfdisk -J /dev/nvme0n1", Out::ok(NVME_TABLE));
        f.on("findmnt -nro SOURCE /run/initramfs/live", Out::ok("/dev/sdb1\n"));
        f.on("lsblk -nrpso PATH,TYPE /dev/sdb1", Out::ok("/dev/sdb1 part\n/dev/sdb disk\n"));
        f
    }

    #[test]
    fn discovers() {
        let f = fake();
        let d = disks(&f);
        let paths: Vec<&str> = d.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["/dev/nvme0n1", "/dev/sda", "/dev/sdb", "/dev/sdc", "/dev/vda", "/dev/vdb"]);

        let nvme = &d[0];
        assert_eq!(nvme.title(), "Samsung SSD 980 PRO 512GB");
        assert_eq!(nvme.contents, ["Encrypted", "Linux", "Windows"]);
        assert!(nvme.has_esp && nvme.gpt && !nvme.in_use && !nvme.live);
        assert_eq!(nvme.partitions, 6);
        assert_eq!(nvme.free, Some((400207872, 600006656)));
        assert_eq!(nvme.unusable(), None);
        assert_eq!(nvme.free_unavailable(), None);
        assert_eq!(nvme.subtitle(), "477 GiB (512 GB)  ·  NVME  ·  /dev/nvme0n1  ·  Encrypted, Linux, Windows");
        assert_eq!(nvme.icon(), "drive-harddisk-symbolic");

        let sda = &d[1];
        assert_eq!(sda.title(), "/dev/sda");
        assert_eq!(sda.size, 2000398934016);
        assert_eq!(sda.sector, 4096);
        assert_eq!(sda.contents, ["Files", "Linux", "Linux (LVM)", "SplashOS", "macOS"]);
        assert!(sda.in_use && !sda.gpt && !sda.removable);
        assert_eq!(sda.unusable().unwrap(), "In use by the running system");
        assert!(sda.free_unavailable().unwrap().contains("MBR"));

        let sdb = &d[2];
        assert!(sdb.live);
        assert!(sdb.has_esp, "upper-case GUIDs count too");
        assert_eq!(sdb.unusable().unwrap(), "This is the installation medium");
        assert_eq!(sdb.icon(), "media-removable-symbolic");

        let sdc = &d[3];
        assert!(sdc.removable);
        assert_eq!(sdc.summary(), "1 partition");
        assert_eq!(sdc.free, None, "sfdisk said nothing");
        assert_eq!(sdc.free_unavailable().unwrap(), "0 MiB free, 46 GiB needed - shrink a partition first (e.g. in Windows Disk Management)");

        let vda = &d[4];
        assert_eq!(vda.summary(), "Empty");
        assert_eq!(vda.free_unavailable().unwrap(), "The disk is empty");
        assert_eq!(vda.subtitle(), "128 GiB (137 GB)  ·  VIRTIO  ·  /dev/vda  ·  Empty");

        let vdb = &d[5];
        assert_eq!(vdb.unusable().unwrap(), "Too small: SplashOS needs 47 GiB");
        assert!(!f.ran("sfdisk -J /dev/vda"), "empty disks are not probed");
        assert!(!f.ran("sfdisk -J /dev/sda"), "MBR disks are not probed");
    }

    #[test]
    fn partition_counts_and_esp_need() {
        let mut d = disks(&fake())[0].clone();
        d.contents.clear();
        assert_eq!(d.summary(), "6 partitions");
        d.has_esp = false;
        assert_eq!(d.free_needed(), 46 * GIB + 512 * crate::units::MIB);
        d.transport.clear();
        assert_eq!(d.subtitle(), "477 GiB (512 GB)  ·  /dev/nvme0n1  ·  6 partitions");
    }

    #[test]
    fn report_lists_everything() {
        let f = fake();
        f.command("mkfs.btrfs");
        f.file("/proc/filesystems", "\tbtrfs\n");
        let r = report(&f);
        assert!(r.starts_with("/dev/nvme0n1  Samsung SSD 980 PRO 512GB\n  477 GiB (512 GB)  ·  NVME"), "{r}");
        assert!(r.contains("  erase: yes\n  alongside: yes, 286 GiB free\n"), "{r}");
        assert!(r.contains("/dev/sdb  SanDisk\n  29 GiB (31 GB)  ·  USB  ·  /dev/sdb  ·  2 partitions\n  not usable: This is the installation medium\n"), "{r}");
        assert!(r.contains("/dev/vda  /dev/vda\n  128 GiB (137 GB)  ·  VIRTIO  ·  /dev/vda  ·  Empty\n  erase: yes\n  alongside: no - The disk is empty\n"), "{r}");
        assert!(r.ends_with("installation medium: /dev/sdb\nbcachefs: mkfs.bcachefs is not on this installation medium\nbtrfs: available\nUEFI: no\n"), "{r}");
        assert!(report(&FakeSys::new()).starts_with("installation medium: -\n"));
    }

    #[test]
    fn loops_on_request() {
        let f = fake();
        f.set_env("SPLASH_INSTALLER_SHOW_LOOP", "1");
        assert!(disks(&f).iter().any(|d| d.path == "/dev/loop0"));
    }

    #[test]
    fn broken_lsblk() {
        let f = FakeSys::new();
        f.on("lsblk -J", Out::fail("no"));
        assert!(disks(&f).is_empty());
        let f = FakeSys::new();
        f.on("lsblk -J", Out::ok("{}"));
        assert!(disks(&f).is_empty());
    }

    #[test]
    fn firmware() {
        let f = FakeSys::new();
        assert!(!uefi(&f));
        f.path("/sys/firmware/efi");
        assert!(uefi(&f));
        let f = FakeSys::new();
        f.set_env("SPLASH_INSTALLER_NO_NVRAM", "1");
        assert!(uefi(&f));
    }
}
