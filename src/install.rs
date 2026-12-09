//! splashos-install: install SplashOS + the Splash Boot Manager to a disk.
//!
//! The backend of the GUI, usable on its own from a root shell. It reports
//! on stdout in the [`crate::protocol`] format and logs to stderr.
//!
//! Boot chain on the installed machine: firmware -> boot manager kernel
//! (EFI stub, `\EFI\SplashOS\splashbm.efi`, command line in the NVRAM
//! entry, first in BootOrder) -> boot manager UI -> kexec SplashOS.

use crate::fs::Filesystem;
use crate::layout::{self, Mode, Table};
use crate::medium::{self, LIVE};
use crate::protocol;
use crate::sys::{Out, Sys};
use crate::units::{human, MIB};
use std::io::Write;
use std::path::Path;

pub const USAGE: &str = "\
splashos-install - install SplashOS + the Splash Boot Manager to a disk

  splashos-install --disk /dev/nvme0n1 --mode wipe --yes [options]
  splashos-install --disk /dev/sda     --mode free --yes [--free-start S --free-sectors N] [options]

--mode wipe   new GPT on the whole disk: ESP + boot manager + SplashOS +
              logs + data. EVERYTHING on the disk is lost.
--mode free   add the SplashOS partitions to unpartitioned space of an
              existing GPT disk (next to Windows / another distro) and reuse
              its EFI System Partition (one is created when there is none).
              Existing partitions are never touched. Without --free-start /
              --free-sectors the largest free region is used.

Options:
  --filesystem bcachefs|btrfs  SplashOS root, logs and data (default bcachefs)
  --root-image PATH         SplashOS root: squashfs image or directory
                            (default: the live medium's LiveOS/squashfs.img)
  --bootmanager-image PATH  boot manager root: squashfs image or directory
                            (default: the live medium's splashos/bootmanager.sqfs)
  --work-dir DIR            mount points (default /run/splashos-install)
  --no-nvram                do not create the firmware boot entry (tests)
  --yes                     required: confirms that partitions are written

Output (stdout): PROGRESS <percent> <message> | ERROR <message> | DONE

Layout (GPT; the labels are what the system looks for at boot):
  ESP          512 MiB  vfat  EFI               \\EFI\\SplashOS\\splashbm.efi
  boot manager   8 GiB  ext4  SplashBootloader  boot manager root + BLS tree
  SplashOS      20 GiB  <fs>  SplashOS          read-only image root
  logs           2 GiB  <fs>  splashos-logs     /var/log
  data         rest     <fs>  splashos-data     /var (+ /home), >= 16 GiB
";

#[derive(Clone, Debug, PartialEq)]
pub struct Opts {
    pub disk: String,
    pub mode: Mode,
    pub free: Option<(u64, u64)>,
    pub fs: Filesystem,
    pub root_image: String,
    pub bm_image: String,
    pub work: String,
    pub nvram: bool,
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Opts),
    Help,
    Bad(String),
}

pub fn parse_args(args: &[String]) -> Parsed {
    let mut disk = None;
    let mut mode = None;
    let (mut start, mut sectors) = (None, None);
    let mut fs = Filesystem::DEFAULT;
    let mut root_image = format!("{LIVE}/LiveOS/squashfs.img");
    let mut bm_image = format!("{LIVE}/splashos/bootmanager.sqfs");
    let mut work = "/run/splashos-install".to_string();
    let (mut nvram, mut yes) = (true, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().ok_or_else(|| format!("{a} needs a value"));
        let r: Result<(), String> = (|| {
            match a.as_str() {
                "--disk" => disk = Some(value()?),
                "--mode" => mode = Some(Mode::parse(&value()?).ok_or("--mode must be wipe or free")?),
                "--filesystem" => fs = Filesystem::parse(&value()?).ok_or("--filesystem must be bcachefs or btrfs")?,
                "--free-start" => start = Some(value()?.parse::<u64>().map_err(|_| "--free-start needs a sector number")?),
                "--free-sectors" => sectors = Some(value()?.parse::<u64>().map_err(|_| "--free-sectors needs a sector count")?),
                "--root-image" => root_image = value()?,
                "--bootmanager-image" => bm_image = value()?,
                "--work-dir" => work = value()?,
                "--no-nvram" => nvram = false,
                "--yes" => yes = true,
                "-h" | "--help" => return Err(String::new()),
                _ => return Err(format!("unknown argument: {a}")),
            }
            Ok(())
        })();
        match r {
            Ok(()) => {}
            Err(e) if e.is_empty() => return Parsed::Help,
            Err(e) => return Parsed::Bad(e),
        }
    }
    let Some(disk) = disk else { return Parsed::Bad("no disk given (--disk)".into()) };
    let Some(mode) = mode else { return Parsed::Bad("--mode must be wipe or free".into()) };
    let free = match (start, sectors) {
        (Some(s), Some(n)) => Some((s, n)),
        (None, None) => None,
        _ => return Parsed::Bad("--free-start and --free-sectors go together".into()),
    };
    if !yes {
        return Parsed::Bad("refusing to write partitions without --yes".into());
    }
    Parsed::Run(Opts { disk, mode, free, fs, root_image, bm_image, work, nvram })
}

/// Entry point of the splashos-install binary: the exit code.
pub fn main(sys: &dyn Sys, args: &[String], out: &mut dyn Write) -> i32 {
    match parse_args(args) {
        Parsed::Help => {
            let _ = write!(out, "{USAGE}");
            0
        }
        Parsed::Bad(e) => {
            let _ = writeln!(out, "{}", protocol::error(&e));
            2
        }
        Parsed::Run(o) => {
            let mut inst = Installer::new(sys, o, out);
            let r = inst.run();
            inst.cleanup();
            match r {
                Ok(()) => {
                    inst.say("DONE");
                    0
                }
                Err(e) => {
                    inst.say(&protocol::error(&e));
                    1
                }
            }
        }
    }
}

/// The partitions the install writes to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parts {
    pub esp: String,
    pub esp_num: u32,
    pub new_esp: bool,
    pub bm: String,
    pub root: String,
    pub logs: String,
    pub data: String,
}

pub struct Installer<'a> {
    sys: &'a dyn Sys,
    o: Opts,
    out: &'a mut dyn Write,
    mounted: Vec<String>,
    /// how often to look for a new partition node (100 ms apart)
    pub tries: u32,
}

type R<T> = Result<T, String>;

/// last line of a failed tool's stderr, for the error message
fn why(o: &Out) -> String {
    match o.stderr.lines().rev().find(|l| !l.trim().is_empty()) {
        Some(l) => format!(" ({})", l.trim()),
        None => String::new(),
    }
}

fn io<T>(r: std::io::Result<T>, what: &str) -> R<T> {
    r.map_err(|e| format!("{what}: {e}"))
}

/// first sorted directory entry of `dir` whose name starts with `prefix`
fn first_entry(dir: &str, prefix: &str) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.starts_with(prefix))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Set `key=value` in a kernel command line (replacing it, or appending).
pub fn set_param(opts: &str, key: &str, value: &str) -> String {
    let mut found = false;
    let mut words: Vec<String> = opts
        .split_whitespace()
        .map(|w| match w.split_once('=') {
            Some((k, _)) if k == key => {
                found = true;
                format!("{key}={value}")
            }
            _ => w.to_string(),
        })
        .collect();
    if !found {
        let at = if key == "root" { 0 } else { words.len() };
        words.insert(at, format!("{key}={value}"));
    }
    words.join(" ")
}

/// The debug entry: no quiet boot, a status display and a debug shell.
pub fn debug_opts(opts: &str) -> String {
    let mut w: Vec<&str> = opts
        .split_whitespace()
        .filter(|w| !matches!(*w, "quiet" | "vt.global_cursor_default=0" | "loglevel=3" | "splashos.bootlogo"))
        .collect();
    w.extend(["systemd.show_status=1", "systemd.debug-shell=1"]);
    w.join(" ")
}

/// `KEY=value` / `KEY="value"` from os-release
pub fn os_release(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|v| !v.is_empty())
}

const DEFAULT_OPTS: &str = "ro systemd.volatile=overlay quiet loglevel=3 vt.global_cursor_default=0 splashos.bootlogo";

impl<'a> Installer<'a> {
    pub fn new(sys: &'a dyn Sys, o: Opts, out: &'a mut dyn Write) -> Installer<'a> {
        Installer { sys, o, out, mounted: Vec::new(), tries: 50 }
    }

    fn say(&mut self, line: &str) {
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }

    fn progress(&mut self, pct: u32, msg: &str) {
        self.say(&protocol::progress(pct, msg));
    }

    fn work(&self, sub: &str) -> String {
        format!("{}/{sub}", self.o.work)
    }

    /// run, or fail with `what` + the tool's complaint
    fn must(&self, cmd: &str, args: &[&str], what: &str) -> R<Out> {
        let o = self.sys.run(cmd, args);
        if o.ok {
            Ok(o)
        } else {
            eprint!("{}", o.stderr);
            Err(format!("{what}{}", why(&o)))
        }
    }

    fn must_input(&self, cmd: &str, args: &[&str], input: &str, what: &str) -> R<Out> {
        let o = self.sys.run_input(cmd, args, input);
        if o.ok {
            Ok(o)
        } else {
            eprint!("{}", o.stderr);
            Err(format!("{what}{}", why(&o)))
        }
    }

    fn mount(&mut self, dev: &str, dir: &str, extra: &[&str]) -> R<()> {
        let mut args: Vec<&str> = extra.to_vec();
        args.extend([dev, dir]);
        self.must("mount", &args, &format!("could not mount {dev}"))?;
        self.mounted.push(dir.to_string());
        Ok(())
    }

    fn umount(&mut self, dir: &str) {
        self.sys.run("umount", &[dir]);
        self.mounted.retain(|m| m != dir);
    }

    /// Unmount whatever is still mounted (also after an error).
    pub fn cleanup(&mut self) {
        while let Some(m) = self.mounted.pop() {
            self.sys.run("umount", &["-R", &m]);
        }
    }

    pub fn run(&mut self) -> R<()> {
        let (sector, bytes) = self.check()?;
        for d in ["root", "bm", "esp"].map(|d| self.work(d)) {
            io(std::fs::create_dir_all(&d), &format!("could not create {d}"))?;
        }
        let parts = self.partition(sector, bytes)?;
        self.format(&parts)?;
        self.copy(&parts)?;
        let bm_cmdline = self.configure(&parts)?;
        self.boot_entry(&parts, &bm_cmdline)?;
        self.progress(99, "Finishing");
        self.sys.run("sync", &[]);
        self.cleanup();
        self.progress(100, "Done");
        Ok(())
    }

    // -----------------------------------------------------------------------
    // checks
    // -----------------------------------------------------------------------
    /// Everything that must hold before a single byte is written:
    /// (sector size, disk size).
    pub fn check(&mut self) -> R<(u64, u64)> {
        let disk = self.o.disk.clone();
        if self.sys.euid() != 0 {
            return Err("must run as root".into());
        }
        if !self.sys.is_block(&disk) {
            return Err(format!("no such disk: {disk}"));
        }
        let ty = self.sys.run("lsblk", &["-dno", "TYPE", &disk]);
        if !matches!(ty.text(), "disk" | "loop") {
            return Err(format!("{disk} is not a whole disk"));
        }
        if self.o.nvram && !self.sys.exists("/sys/firmware/efi") {
            return Err("this machine did not boot in UEFI mode; SplashOS needs UEFI".into());
        }
        for (img, what) in [(&self.o.root_image, "SplashOS"), (&self.o.bm_image, "boot manager")] {
            if !self.sys.exists(img) {
                return Err(format!("{what} image not found: {img}"));
            }
        }
        if let Some(e) = self.o.fs.unavailable(self.sys) {
            return Err(format!("{} cannot be used: {e}", self.o.fs.title()));
        }
        // never install onto the medium we are running from
        if medium::live_disks(self.sys).contains(&self.sys.canonicalize(&disk)) {
            return Err(format!("{disk} is the installation medium"));
        }
        let mps = self.sys.run("lsblk", &["-nro", "MOUNTPOINTS", &disk]);
        if mps.stdout.lines().any(|l| !l.trim().is_empty() && l.trim() != "[SWAP]") {
            return Err(format!("{disk} has mounted partitions; unmount them first"));
        }
        let swaps = self.sys.run("lsblk", &["-nrpo", "PATH,FSTYPE", &disk]);
        for l in swaps.stdout.lines() {
            if let Some((p, "swap")) = l.split_once(' ') {
                self.sys.run("swapoff", &[p]);
            }
        }
        let sector = self.sys.run("blockdev", &["--getss", &disk]).text().parse::<u64>().ok().filter(|s| *s >= 512);
        let bytes = self.sys.run("blockdev", &["--getsize64", &disk]).text().parse::<u64>().ok();
        match (sector, bytes) {
            (Some(s), Some(b)) => Ok((s, b)),
            _ => Err(format!("could not read the size of {disk}")),
        }
    }

    // -----------------------------------------------------------------------
    // 1. partitions
    // -----------------------------------------------------------------------
    fn table(&self) -> Option<Table> {
        Table::parse(&self.sys.run("sfdisk", &["-J", &self.o.disk]).stdout)
    }

    fn wait_for(&self, node: &str) -> R<()> {
        self.sys.run("udevadm", &["settle"]);
        for i in 0..self.tries {
            if self.sys.exists(node) {
                return Ok(());
            }
            if i + 1 < self.tries {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        Err(format!("partition {node} did not appear"))
    }

    pub fn partition(&mut self, sector: u64, bytes: u64) -> R<Parts> {
        let disk = self.o.disk.clone();
        self.progress(1, &format!("Preparing {disk}"));
        let mut p = Parts::default();
        let nodes: Vec<String> = if self.o.mode == Mode::Wipe {
            if bytes < layout::wipe_needed() {
                return Err(format!("{disk} is too small: {}, SplashOS needs {}", human(bytes), human(layout::wipe_needed())));
            }
            self.progress(3, "Creating partitions");
            self.must("wipefs", &["-a", "-q", &disk], &format!("could not wipe {disk}"))?;
            let script = layout::sfdisk_script(&layout::wipe_parts(sector), true);
            self.must_input("sfdisk", &["-q", "--wipe", "always", "--wipe-partitions", "always", &disk], &script, "sfdisk failed")?;
            let mut t = self.table().map(|t| t.parts).unwrap_or_default();
            t.sort_by_key(|x| x.start);
            if t.len() != 5 {
                return Err(format!("could not find the new partitions on {disk}"));
            }
            p.esp_num = t[0].number().unwrap_or(1);
            p.new_esp = true;
            t.into_iter().map(|x| x.node).collect()
        } else {
            let t = self.table().filter(|t| t.label == "gpt");
            let Some(t) = t else {
                return Err(format!("{disk} has no GPT partition table (free-space installs need GPT/UEFI)"));
            };
            let region = match self.o.free {
                Some((s, n)) => Some(layout::align_region(s, n, sector)),
                None => t.largest_free(),
            };
            let Some((start, len)) = region.filter(|r| r.1 > 0) else {
                return Err(format!("{disk} has no free space"));
            };
            let list = self.sys.run("lsblk", &["-nrpo", "PATH,PARTTYPE", &disk]);
            let esp = list.stdout.lines().filter_map(|l| l.split_once(' ')).find(|(_, ty)| layout::is_esp(ty.trim())).map(|(p, _)| p.to_string());
            let need = layout::free_needed(esp.is_some());
            let free = len * sector;
            if free < need {
                return Err(format!("not enough free space on {disk}: {} free, SplashOS needs {}", human(free), human(need)));
            }
            if let Some(esp) = &esp {
                // the reused ESP must have room for the boot manager kernel
                let dir = self.work("esp");
                self.mount(esp, &dir, &["-o", "ro"]).map_err(|_| format!("could not mount the EFI System Partition {esp}"))?;
                let avail = self.sys.free_bytes(&dir).unwrap_or(0);
                self.umount(&dir);
                if avail < layout::ESP_NEED {
                    return Err(format!(
                        "the EFI System Partition {esp} is full ({} MiB free, need {} MiB)",
                        avail / MIB,
                        layout::ESP_NEED / MIB
                    ));
                }
                let name = esp.rsplit('/').next().unwrap_or(esp);
                p.esp_num = self
                    .sys
                    .read(&format!("/sys/class/block/{name}/partition"))
                    .and_then(|n| n.trim().parse().ok())
                    .ok_or_else(|| format!("could not read the partition number of {esp}"))?;
                p.esp = esp.clone();
            }
            p.new_esp = esp.is_none();
            self.progress(3, "Creating partitions in the free space");
            let plan = layout::free_parts(start, len, sector, p.new_esp);
            let script = layout::sfdisk_script(&plan, false);
            self.must_input("sfdisk", &["-q", "--append", "--wipe-partitions", "always", &disk], &script, "sfdisk could not add the partitions")?;
            // find the new partitions by their start sector (sfdisk fills
            // gaps in the numbering: numbers say nothing about the order)
            let t = self.table().unwrap_or(Table { label: String::new(), sector, first: 0, last: 0, parts: Vec::new() });
            let mut nodes = Vec::new();
            for part in &plan {
                let st = part.start.unwrap_or(0);
                let found = t.by_start(st).ok_or_else(|| format!("could not find the new partition at sector {st}"))?;
                nodes.push(found.node.clone());
            }
            if p.new_esp {
                p.esp_num = t.by_start(start).and_then(|x| x.number()).unwrap_or(0);
            }
            nodes
        };
        let mut nodes = nodes.into_iter();
        if p.new_esp {
            p.esp = nodes.next().unwrap_or_default();
        }
        p.bm = nodes.next().unwrap_or_default();
        p.root = nodes.next().unwrap_or_default();
        p.logs = nodes.next().unwrap_or_default();
        p.data = nodes.next().unwrap_or_default();

        if !self.sys.run("partprobe", &[&disk]).ok {
            self.sys.run("blockdev", &["--rereadpt", &disk]);
        }
        for n in [&p.esp, &p.bm, &p.root, &p.logs, &p.data] {
            self.wait_for(n)?;
        }
        eprintln!("ESP {}, boot manager {}, root {}, logs {}, data {}", p.esp, p.bm, p.root, p.logs, p.data);
        Ok(p)
    }

    // -----------------------------------------------------------------------
    // 2. file systems
    // -----------------------------------------------------------------------
    pub fn format(&mut self, p: &Parts) -> R<()> {
        self.progress(6, "Formatting");
        if p.new_esp {
            self.must("mkfs.vfat", &["-F", "32", "-n", layout::LABEL_ESP, &p.esp], "could not format the EFI System Partition")?;
        }
        self.must("mkfs.ext4", &["-q", "-F", "-L", layout::LABEL_BM, &p.bm], &format!("could not format {}", p.bm))?;
        let fs = self.o.fs;
        for (dev, label) in [(&p.root, layout::LABEL_ROOT), (&p.logs, layout::LABEL_LOGS), (&p.data, layout::LABEL_DATA)] {
            let (cmd, args) = fs.mkfs_args(label, dev);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            self.must(&cmd, &args, &format!("could not format {dev} as {}", fs.name()))?;
        }
        self.sys.run("udevadm", &["settle"]);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 3. copy the images
    // -----------------------------------------------------------------------
    fn copy_image(&mut self, src: &str, dest: &str, from: u32, to: u32, msg: &str) -> R<()> {
        if Path::new(src).is_dir() {
            self.progress(from, msg);
            let script = "tar -C \"$1\" --one-file-system --xattrs --xattrs-include='*' --acls -cpf - . \
                          | tar -C \"$2\" --xattrs --xattrs-include='*' --acls --numeric-owner -xpf -";
            self.must("sh", &["-c", script, "sh", src, dest], &format!("copying {src} failed"))?;
            self.progress(to, msg);
            return Ok(());
        }
        // squashfs image: unsquashfs -percentage prints one number per update
        let mut last = None;
        let out = &mut *self.out;
        let o = self.sys.run_stream("unsquashfs", &["-f", "-percentage", "-d", dest, src], &mut |l| {
            if let Ok(pct) = l.trim().parse::<u32>() {
                let p = from + (to - from) * pct.min(100) / 100;
                if last != Some(p) {
                    let _ = writeln!(out, "{}", protocol::progress(p, msg));
                    let _ = out.flush();
                    last = Some(p);
                }
            }
        });
        if !o.ok {
            eprint!("{}", o.stderr);
            return Err(format!("unpacking {src} failed{}", why(&o)));
        }
        Ok(())
    }

    pub fn copy(&mut self, p: &Parts) -> R<()> {
        let (root, bm) = (self.work("root"), self.work("bm"));
        let fs = self.o.fs.name();
        self.mount(&p.root, &root, &["-t", fs])?;
        self.mount(&p.bm, &bm, &["-t", "ext4"])?;
        let (ri, bi) = (self.o.root_image.clone(), self.o.bm_image.clone());
        self.copy_image(&ri, &root, 8, 70, "Copying SplashOS")?;
        self.copy_image(&bi, &bm, 70, 92, "Copying the Splash Boot Manager")?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 4. configure the installed system; returns the boot manager cmdline
    // -----------------------------------------------------------------------
    pub fn configure(&mut self, p: &Parts) -> R<String> {
        self.progress(93, "Configuring");
        let (root, bm) = (self.work("root"), self.work("bm"));
        let id = |dev: &str, tag: &str| self.sys.run("blkid", &["-s", tag, "-o", "value", dev]).text().to_string();
        let root_uuid = id(&p.root, "UUID");
        let bm_partuuid = id(&p.bm, "PARTUUID");
        if root_uuid.is_empty() || bm_partuuid.is_empty() {
            return Err("could not read the new partition IDs".into());
        }

        // a machine ID of its own (the image carries the build machine's)
        let uuid = self.sys.read("/proc/sys/kernel/random/uuid").unwrap_or_default().trim().replace('-', "");
        if uuid.len() != 32 {
            return Err("could not generate a machine ID".into());
        }
        io(std::fs::write(format!("{root}/etc/machine-id"), format!("{uuid}\n")), "could not write the machine ID")?;

        // SplashOS kernel command line: the image's own (grub.cfg written by
        // the desktop edition), pointed at the new root and its file system
        let fs = self.o.fs.name();
        let root_arg = format!("UUID={root_uuid}");
        let grub_path = format!("{root}/boot/grub/grub.cfg");
        let grub = std::fs::read_to_string(&grub_path).ok();
        let image_opts = grub.as_deref().and_then(|g| {
            g.lines().find_map(|l| {
                let mut w = l.split_whitespace();
                (w.next() == Some("linux")).then(|| w.skip(1).collect::<Vec<_>>().join(" "))
            })
        });
        let opts = image_opts.filter(|o| !o.is_empty()).unwrap_or_else(|| DEFAULT_OPTS.into());
        let opts = set_param(&set_param(&opts, "root", &root_arg), "rootfstype", fs);
        if let Some(g) = grub {
            let fixed: Vec<String> = g
                .lines()
                .map(|l| {
                    let indent = &l[..l.len() - l.trim_start().len()];
                    let mut w = l.split_whitespace();
                    if w.next() != Some("linux") {
                        return l.to_string();
                    }
                    let kernel = w.next().unwrap_or("");
                    let rest = set_param(&set_param(&w.collect::<Vec<_>>().join(" "), "root", &root_arg), "rootfstype", fs);
                    format!("{indent}linux {kernel} {rest}")
                })
                .collect();
            io(std::fs::write(&grub_path, fixed.join("\n") + "\n"), "could not update grub.cfg")?;
        }
        let debug = debug_opts(&opts);

        let kver = first_entry(&format!("{root}/lib/modules"), "");
        let kernel = first_entry(&format!("{root}/boot"), "vmlinuz-");
        let (Some(kver), Some(kernel)) = (kver, kernel) else {
            return Err("the SplashOS image has no kernel/initramfs in /boot".into());
        };
        let kernel = format!("{root}/boot/{kernel}");
        let initrd = format!("{root}/boot/initramfs-{kver}.img");
        if !Path::new(&initrd).is_file() {
            return Err("the SplashOS image has no kernel/initramfs in /boot".into());
        }
        let osr = std::fs::read_to_string(format!("{root}/etc/os-release")).unwrap_or_default();
        let version = os_release(&osr, "VERSION_ID").unwrap_or_else(|| "0.0.1".into());
        let name = os_release(&osr, "PRETTY_NAME").unwrap_or_else(|| "SplashOS".into());

        // boot manager: SplashOS kernel snapshot + BLS entries
        let Some(bm_kernel) = first_entry(&format!("{bm}/boot"), "vmlinuz-") else {
            return Err("the boot manager image has no kernel in /boot".into());
        };
        for d in ["loader", "splashos", "debian"] {
            let _ = std::fs::remove_dir_all(format!("{bm}/{d}"));
        }
        for d in [format!("{bm}/splashos/{kver}"), format!("{bm}/loader/entries")] {
            io(std::fs::create_dir_all(&d), &format!("could not create {d}"))?;
        }
        for (from, to) in [(&kernel, "linux"), (&initrd, "initrd")] {
            io(std::fs::copy(from, format!("{bm}/splashos/{kver}/{to}")), &format!("could not copy {from}"))?;
        }
        let entry = |title: &str, o: &str| {
            format!("title   {title}\nlinux   /splashos/{kver}/linux\ninitrd  /splashos/{kver}/initrd\noptions {o}\n")
        };
        let files = [
            ("loader.conf".to_string(), format!("# $BOOT/loader/loader.conf (written by splashos-install)\ntimeout 3\ndefault splashos-{version}*\n")),
            (format!("entries/splashos-{version}.conf"), entry(&name, &opts)),
            (format!("entries/splashos-debug-{version}.conf"), entry(&format!("{name} (debug)"), &debug)),
            (
                "entries/rescue.conf".to_string(),
                format!("title   Rescue shell\nlinux   /boot/{bm_kernel}\noptions root=PARTUUID={bm_partuuid} ro rootwait init=/bin/bash\n"),
            ),
        ];
        for (path, text) in files {
            let path = format!("{bm}/loader/{path}");
            io(std::fs::write(&path, text), &format!("could not write {path}"))?;
        }
        Ok(format!("root=PARTUUID={bm_partuuid} ro rootwait init=/sbin/init quiet vt.global_cursor_default=0"))
    }

    // -----------------------------------------------------------------------
    // 5. ESP + firmware boot entry
    // -----------------------------------------------------------------------
    pub fn boot_entry(&mut self, p: &Parts, bm_cmdline: &str) -> R<()> {
        self.progress(96, "Installing the boot manager");
        let (esp, bm) = (self.work("esp"), self.work("bm"));
        self.mount(&p.esp, &esp, &[]).map_err(|_| "could not mount the EFI System Partition".to_string())?;
        let bm_kernel = first_entry(&format!("{bm}/boot"), "vmlinuz-").unwrap_or_default();
        io(std::fs::create_dir_all(format!("{esp}/EFI/SplashOS")), "could not create \\EFI\\SplashOS")?;
        io(
            std::fs::copy(format!("{bm}/boot/{bm_kernel}"), format!("{esp}/EFI/SplashOS/splashbm.efi")),
            "could not copy the boot manager to the ESP",
        )?;
        io(std::fs::write(format!("{esp}/EFI/SplashOS/cmdline.txt"), format!("{bm_cmdline}\n")), "could not write cmdline.txt")?;
        self.sys.run("sync", &[]);

        if self.o.nvram {
            // replace an earlier install's entry, then create ours (a new
            // entry goes first in BootOrder: the boot manager becomes the
            // default; GRUB/Windows stay bootable from its menu)
            let list = self.sys.run("efibootmgr", &[]);
            for n in old_entries(&list.stdout) {
                self.sys.run("efibootmgr", &["-q", "-b", &n, "-B"]);
            }
            let part = p.esp_num.to_string();
            self.must(
                "efibootmgr",
                &["-q", "--create", "--disk", &self.o.disk, "--part", &part, "--label", "SplashOS", "--loader", "\\EFI\\SplashOS\\splashbm.efi", "--unicode", bm_cmdline],
                "could not create the firmware boot entry (efibootmgr)",
            )?;
        }
        Ok(())
    }
}

/// Boot numbers of existing "SplashOS" entries in `efibootmgr` output.
pub fn old_entries(list: &str) -> Vec<String> {
    list.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("Boot")?;
            let (num, label) = rest.split_at_checked(4)?;
            if !num.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let label = label.trim_start_matches('*').trim_start();
            let name = label.split('\t').next().unwrap_or("");
            let name = name.split("  ").next().unwrap_or("");
            (name.trim_end() == "SplashOS").then(|| num.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests;
