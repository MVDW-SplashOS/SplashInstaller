//! The file system of the SplashOS partitions (root, logs, data).
//!
//! The ESP stays FAT32 (firmware) and the boot manager partition ext4: the
//! boot manager kernel mounts its root without an initramfs, and bcachefs
//! is an out-of-tree module since Linux 6.18.

use crate::sys::Sys;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filesystem {
    Bcachefs,
    Btrfs,
}

impl Filesystem {
    pub const ALL: [Filesystem; 2] = [Filesystem::Bcachefs, Filesystem::Btrfs];
    pub const DEFAULT: Filesystem = Filesystem::Bcachefs;

    /// kernel / mount name
    pub fn name(self) -> &'static str {
        match self {
            Filesystem::Bcachefs => "bcachefs",
            Filesystem::Btrfs => "btrfs",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Filesystem::Bcachefs => "bcachefs",
            Filesystem::Btrfs => "Btrfs",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Filesystem::Bcachefs => "Checksums, compression and snapshots; the SplashOS default",
            Filesystem::Btrfs => "Checksums, compression and snapshots; part of the mainline kernel",
        }
    }

    pub fn parse(s: &str) -> Option<Filesystem> {
        Filesystem::ALL.into_iter().find(|f| f.name() == s)
    }

    fn mkfs(self) -> String {
        format!("mkfs.{}", self.name())
    }

    /// The mkfs command line for a labelled, force-formatted partition.
    pub fn mkfs_args(self, label: &str, dev: &str) -> (String, Vec<String>) {
        let args = match self {
            Filesystem::Bcachefs => vec!["-f", "-L", label, dev],
            Filesystem::Btrfs => vec!["-f", "-q", "-L", label, dev],
        };
        (self.mkfs(), args.into_iter().map(String::from).collect())
    }

    /// Why the running system cannot create and mount this file system, if
    /// it cannot: the installer formats the partitions and mounts the new
    /// root to copy SplashOS into it.
    pub fn unavailable(self, sys: &dyn Sys) -> Option<String> {
        if !sys.which(&self.mkfs()) {
            return Some(format!("{} is not on this installation medium", self.mkfs()));
        }
        let builtin = sys
            .read("/proc/filesystems")
            .is_some_and(|t| t.lines().any(|l| l.split_whitespace().last() == Some(self.name())));
        // modprobe -n: would the module load (it exists for this kernel)?
        if !builtin && !sys.run("modprobe", &["-n", "-q", self.name()]).ok {
            return Some(format!("The running kernel has no {} support", self.title()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{FakeSys, Out};

    #[test]
    fn names() {
        assert_eq!(Filesystem::DEFAULT, Filesystem::Bcachefs);
        for f in Filesystem::ALL {
            assert_eq!(Filesystem::parse(f.name()), Some(f));
            assert!(!f.title().is_empty() && !f.description().is_empty());
        }
        assert_eq!(Filesystem::Btrfs.title(), "Btrfs");
        assert_eq!(Filesystem::parse("ext4"), None);
    }

    #[test]
    fn mkfs_lines() {
        let (c, a) = Filesystem::Bcachefs.mkfs_args("SplashOS", "/dev/sda3");
        assert_eq!((c.as_str(), a.join(" ").as_str()), ("mkfs.bcachefs", "-f -L SplashOS /dev/sda3"));
        let (c, a) = Filesystem::Btrfs.mkfs_args("splashos-data", "/dev/sda5");
        assert_eq!((c.as_str(), a.join(" ").as_str()), ("mkfs.btrfs", "-f -q -L splashos-data /dev/sda5"));
    }

    #[test]
    fn availability() {
        let f = FakeSys::new();
        assert_eq!(Filesystem::Btrfs.unavailable(&f).unwrap(), "mkfs.btrfs is not on this installation medium");

        f.command("mkfs.btrfs").command("mkfs.bcachefs");
        f.file("/proc/filesystems", "nodev\tproc\n\text4\n\tbtrfs\n");
        assert_eq!(Filesystem::Btrfs.unavailable(&f), None);
        // not registered yet, but the module is there
        assert_eq!(Filesystem::Bcachefs.unavailable(&f), None);
        assert!(f.ran("modprobe -n -q bcachefs"));

        f.first("modprobe -n -q bcachefs", Out::fail("not found"));
        assert_eq!(Filesystem::Bcachefs.unavailable(&f).unwrap(), "The running kernel has no bcachefs support");
        f.files.borrow_mut().clear();
        assert!(Filesystem::Bcachefs.unavailable(&f).is_some());
    }
}
