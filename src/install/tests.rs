//! Backend tests against a scripted system ([`FakeSys`]): every check, every
//! failure, both modes and both file systems. Mounts are no-ops, so the
//! "mounted" directories under the work dir are prepared by the test.
//! (tests/e2e.rs runs the real thing on loop devices.)

use super::*;
use crate::sys::FakeSys;
use crate::units::GIB;
use std::path::PathBuf;

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("splash-installer-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    pub fn path(&self, sub: &str) -> String {
        self.0.join(sub).to_string_lossy().into_owned()
    }

    pub fn write(&self, sub: &str, text: &str) {
        let p = self.0.join(sub);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    pub fn read(&self, sub: &str) -> String {
        std::fs::read_to_string(self.0.join(sub)).unwrap_or_default()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const GRUB: &str = "set default=0\nmenuentry \"SplashOS\" {\n    linux /boot/vmlinuz-7.1.8 root=UUID=old ro systemd.volatile=overlay quiet loglevel=3 splashos.bootlogo\n}\n";

/// table after the wipe-mode sfdisk run
const WIPED: &str = r#"{"partitiontable": {"label": "gpt", "firstlba": 2048, "lastlba": 209715166, "sectorsize": 512, "partitions": [
    {"node": "/dev/sda2", "start": 1050624, "size": 16777216}, {"node": "/dev/sda1", "start": 2048, "size": 1048576},
    {"node": "/dev/sda3", "start": 17827840, "size": 41943040}, {"node": "/dev/sda4", "start": 59770880, "size": 4194304},
    {"node": "/dev/sda5", "start": 63965184, "size": 145749983}]}}"#;

/// an existing Windows disk: ESP + NTFS, ~70 GiB free at the end
const WINDOWS: &str = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 209715166, "sectorsize": 512, "partitions": [
    {"node": "/dev/sda1", "start": 2048, "size": 204800}, {"node": "/dev/sda2", "start": 206848, "size": 62914560}]}}"#;

struct Env {
    f: FakeSys,
    t: TempDir,
    o: Opts,
}

fn env(mode: Mode, fs: Filesystem) -> Env {
    let t = TempDir::new("install");
    let f = FakeSys::new();
    f.block("/dev/sda").path("/sys/firmware/efi");
    f.on("lsblk -dno TYPE /dev/sda", Out::ok("disk\n"));
    f.on("lsblk -nrpo PATH,FSTYPE /dev/sda", Out::ok("/dev/sda1 vfat\n/dev/sda9 swap\n"));
    f.on("lsblk -nro MOUNTPOINTS /dev/sda", Out::ok("\n[SWAP]\n"));
    f.on("blockdev --getss", Out::ok("512\n"));
    f.on("blockdev --getsize64", Out::ok(&(100 * GIB).to_string()));
    f.on("blkid -s UUID", Out::ok("1111-root\n"));
    f.on("blkid -s PARTUUID", Out::ok("2222-bm\n"));
    f.on("unsquashfs", Out::ok("0\n0\n50\nnoise\n100\n"));
    f.on("efibootmgr -q --create", Out::ok(""));
    f.on("efibootmgr", Out::ok("BootCurrent: 0001\nBoot0001* Windows Boot Manager\tHD(1)\nBoot0004* SplashOS\tHD(1)\nBoot000A  SplashOS  HD(1)\n"));
    f.file("/proc/sys/kernel/random/uuid", "0b3c2f6e-7a51-4d27-9a43-0123456789ab\n");
    f.file("/proc/filesystems", "nodev\tsysfs\n\tbcachefs\n\tbtrfs\n");
    f.command("mkfs.bcachefs").command("mkfs.btrfs");
    f.uid.set(0);
    f.free.set(Some(200 * MIB));
    for n in 1..=9 {
        f.block(&format!("/dev/sda{n}"));
    }
    match mode {
        Mode::Wipe => {
            f.on("sfdisk -J /dev/sda", Out::ok(WIPED));
        }
        Mode::Free => {
            f.on("sfdisk -J /dev/sda", Out::ok(WINDOWS));
            f.on("lsblk -nrpo PATH,PARTTYPE /dev/sda", Out::ok("/dev/sda1 c12a7328-f81f-11d2-ba4b-00a0c93ec93b\n/dev/sda2 ebd0a0a2\n"));
            f.file("/sys/class/block/sda1/partition", "1\n");
        }
    }
    // the images: a directory (root) and a squashfs file (boot manager)
    t.write("img/root/etc/os-release", "x");
    t.write("img/bm.sqfs", "hsqs");
    f.path(&t.path("img/root")).path(&t.path("img/bm.sqfs"));
    // what the copies leave in the mounted partitions
    t.write("work/root/boot/vmlinuz-7.1.8-splashos", "kernel");
    t.write("work/root/boot/initramfs-7.1.8.img", "initrd");
    t.write("work/root/lib/modules/7.1.8/modules.dep", "");
    t.write("work/root/etc/os-release", "NAME=SplashOS\nVERSION_ID=\"dev-0.0.1\"\nPRETTY_NAME=\"SplashOS DEV-0.0.1 (Kokomi)\"\n");
    t.write("work/root/boot/grub/grub.cfg", GRUB);
    t.write("work/bm/boot/vmlinuz-7.1.8", "bm-kernel");
    t.write("work/bm/loader/entries/stale.conf", "old");
    t.write("work/bm/debian/x", "old");
    let o = Opts {
        disk: "/dev/sda".into(),
        mode,
        free: None,
        fs,
        root_image: t.path("img/root"),
        bm_image: t.path("img/bm.sqfs"),
        work: t.path("work"),
        nvram: true,
    };
    Env { f, t, o }
}

/// the table after an alongside install added its partitions
fn add_free_parts(e: &Env, with_esp: bool) {
    let plan = layout::free_parts(63121408, 146591744, 512, with_esp);
    let mut parts = vec![
        r#"{"node": "/dev/sda1", "start": 2048, "size": 204800}"#.to_string(),
        r#"{"node": "/dev/sda2", "start": 206848, "size": 62914560}"#.to_string(),
    ];
    for (i, p) in plan.iter().enumerate() {
        parts.push(format!(r#"{{"node": "/dev/sda{}", "start": {}, "size": {}}}"#, i + 3, p.start.unwrap(), p.size.unwrap()));
    }
    let json = format!(r#"{{"partitiontable": {{"label": "gpt", "firstlba": 34, "lastlba": 209715166, "sectorsize": 512, "partitions": [{}]}}}}"#, parts.join(","));
    // once rules queue up: the table before the append, then after it
    e.f.once("sfdisk -J /dev/sda", Out::ok(WINDOWS));
    e.f.once("sfdisk -J /dev/sda", Out::ok(&json));
}

fn run(e: &Env) -> (R<()>, String) {
    let mut out = Vec::new();
    let r = {
        let mut i = Installer::new(&e.f, e.o.clone(), &mut out);
        i.tries = 1;
        let r = i.run();
        i.cleanup();
        r
    };
    (r, String::from_utf8(out).unwrap())
}

fn err(e: &Env) -> String {
    run(e).0.unwrap_err()
}

fn args(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

// ---------------------------------------------------------------------------
// arguments
// ---------------------------------------------------------------------------
#[test]
fn parse_defaults() {
    let Parsed::Run(o) = parse_args(&args("--disk /dev/sda --mode wipe --yes")) else { panic!() };
    assert_eq!(o.fs, Filesystem::Bcachefs);
    assert_eq!(o.root_image, "/run/initramfs/live/LiveOS/squashfs.img");
    assert_eq!(o.bm_image, "/run/initramfs/live/splashos/bootmanager.sqfs");
    assert_eq!(o.work, "/run/splashos-install");
    assert!(o.nvram && o.free.is_none());
}

#[test]
fn parse_everything() {
    let a = args("--disk /dev/sdb --mode free --free-start 2048 --free-sectors 4096 --filesystem btrfs --root-image /r --bootmanager-image /b --work-dir /w --no-nvram --yes");
    assert_eq!(
        parse_args(&a),
        Parsed::Run(Opts {
            disk: "/dev/sdb".into(),
            mode: Mode::Free,
            free: Some((2048, 4096)),
            fs: Filesystem::Btrfs,
            root_image: "/r".into(),
            bm_image: "/b".into(),
            work: "/w".into(),
            nvram: false
        })
    );
}

#[test]
fn parse_errors() {
    let bad = |s: &str| match parse_args(&args(s)) {
        Parsed::Bad(e) => e,
        other => panic!("{s}: {other:?}"),
    };
    assert_eq!(parse_args(&args("--help")), Parsed::Help);
    assert_eq!(parse_args(&args("--disk x -h")), Parsed::Help);
    assert_eq!(bad("--disk"), "--disk needs a value");
    assert_eq!(bad("--bogus"), "unknown argument: --bogus");
    assert_eq!(bad("--mode erase"), "--mode must be wipe or free");
    assert_eq!(bad("--filesystem ext4"), "--filesystem must be bcachefs or btrfs");
    assert_eq!(bad("--free-start x"), "--free-start needs a sector number");
    assert_eq!(bad("--free-sectors x"), "--free-sectors needs a sector count");
    assert_eq!(bad("--mode wipe --yes"), "no disk given (--disk)");
    assert_eq!(bad("--disk /dev/sda --yes"), "--mode must be wipe or free");
    assert_eq!(bad("--disk /dev/sda --mode free --free-start 1 --yes"), "--free-start and --free-sectors go together");
    assert_eq!(bad("--disk /dev/sda --mode wipe"), "refusing to write partitions without --yes");
}

#[test]
fn main_exit_codes() {
    let f = FakeSys::new();
    f.uid.set(1000);
    let mut out = Vec::new();
    assert_eq!(main(&f, &args("--help"), &mut out), 0);
    assert!(String::from_utf8_lossy(&out).contains("--filesystem bcachefs|btrfs"));
    let mut out = Vec::new();
    assert_eq!(main(&f, &args("--nope"), &mut out), 2);
    assert_eq!(String::from_utf8_lossy(&out), "ERROR unknown argument: --nope\n");
    let mut out = Vec::new();
    assert_eq!(main(&f, &args("--disk /dev/sda --mode wipe --yes"), &mut out), 1);
    assert_eq!(String::from_utf8_lossy(&out), "ERROR must run as root\n");
}

#[test]
fn main_success() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    let a: Vec<String> = [
        "--disk", "/dev/sda", "--mode", "wipe", "--yes", "--root-image", &e.o.root_image, "--bootmanager-image", &e.o.bm_image,
        "--work-dir", &e.o.work,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut out = Vec::new();
    assert_eq!(main(&e.f, &a, &mut out), 0);
    let out = String::from_utf8(out).unwrap();
    assert!(out.starts_with("PROGRESS 1 Preparing /dev/sda\n"));
    assert!(out.ends_with("PROGRESS 100 Done\nDONE\n"));
}

// ---------------------------------------------------------------------------
// complete installs
// ---------------------------------------------------------------------------
#[test]
fn wipe_bcachefs() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    let (r, out) = run(&e);
    r.unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        [
            "PROGRESS 1 Preparing /dev/sda",
            "PROGRESS 3 Creating partitions",
            "PROGRESS 6 Formatting",
            "PROGRESS 8 Copying SplashOS",
            "PROGRESS 70 Copying SplashOS",
            "PROGRESS 70 Copying the Splash Boot Manager",
            "PROGRESS 81 Copying the Splash Boot Manager",
            "PROGRESS 92 Copying the Splash Boot Manager",
            "PROGRESS 93 Configuring",
            "PROGRESS 96 Installing the boot manager",
            "PROGRESS 99 Finishing",
            "PROGRESS 100 Done",
        ]
    );
    let f = &e.f;
    assert!(f.ran("swapoff /dev/sda9"));
    assert!(f.ran("wipefs -a -q /dev/sda"));
    assert!(f.inputs.borrow()[0].starts_with("label: gpt\nsize=1048576, type=C12A7328"));
    assert!(f.ran("mkfs.vfat -F 32 -n EFI /dev/sda1"));
    assert!(f.ran("mkfs.ext4 -q -F -L SplashBootloader /dev/sda2"));
    assert!(f.ran("mkfs.bcachefs -f -L SplashOS /dev/sda3"));
    assert!(f.ran("mkfs.bcachefs -f -L splashos-logs /dev/sda4"));
    assert!(f.ran("mkfs.bcachefs -f -L splashos-data /dev/sda5"));
    assert!(f.ran(&format!("mount -t bcachefs /dev/sda3 {}", e.t.path("work/root"))));
    assert!(f.ran(&format!("mount -t ext4 /dev/sda2 {}", e.t.path("work/bm"))));
    assert!(f.ran(&format!("unsquashfs -f -percentage -d {} {}", e.t.path("work/bm"), e.o.bm_image)));
    assert!(f.ran("efibootmgr -q -b 0004 -B"));
    assert!(f.ran("efibootmgr -q -b 000A -B"));
    assert!(!f.ran("efibootmgr -q -b 0001"));
    assert!(f.ran("efibootmgr -q --create --disk /dev/sda --part 1 --label SplashOS --loader \\EFI\\SplashOS\\splashbm.efi --unicode root=PARTUUID=2222-bm ro rootwait"));
    assert!(f.ran(&format!("umount -R {}", e.t.path("work/esp"))));

    let t = &e.t;
    assert_eq!(t.read("work/root/etc/machine-id"), "0b3c2f6e7a514d279a430123456789ab\n");
    let entry = t.read("work/bm/loader/entries/splashos-dev-0.0.1.conf");
    assert_eq!(
        entry,
        "title   SplashOS DEV-0.0.1 (Kokomi)\nlinux   /splashos/7.1.8/linux\ninitrd  /splashos/7.1.8/initrd\n\
         options root=UUID=1111-root ro systemd.volatile=overlay quiet loglevel=3 splashos.bootlogo rootfstype=bcachefs\n"
    );
    let debug = t.read("work/bm/loader/entries/splashos-debug-dev-0.0.1.conf");
    assert!(debug.contains("options root=UUID=1111-root ro systemd.volatile=overlay rootfstype=bcachefs systemd.show_status=1 systemd.debug-shell=1\n"));
    assert!(t.read("work/bm/loader/loader.conf").contains("default splashos-dev-0.0.1*"));
    assert!(t.read("work/bm/loader/entries/rescue.conf").contains("linux   /boot/vmlinuz-7.1.8\noptions root=PARTUUID=2222-bm"));
    assert_eq!(t.read("work/bm/splashos/7.1.8/linux"), "kernel");
    assert_eq!(t.read("work/bm/splashos/7.1.8/initrd"), "initrd");
    assert!(!e.t.0.join("work/bm/loader/entries/stale.conf").exists());
    assert!(!e.t.0.join("work/bm/debian").exists());
    assert!(t.read("work/root/boot/grub/grub.cfg").contains("    linux /boot/vmlinuz-7.1.8 root=UUID=1111-root ro systemd.volatile=overlay quiet loglevel=3 splashos.bootlogo rootfstype=bcachefs\n"));
    assert_eq!(t.read("work/esp/EFI/SplashOS/splashbm.efi"), "bm-kernel");
    assert_eq!(t.read("work/esp/EFI/SplashOS/cmdline.txt"), "root=PARTUUID=2222-bm ro rootwait init=/sbin/init quiet vt.global_cursor_default=0\n");
}

#[test]
fn wipe_btrfs_without_nvram() {
    let mut e = env(Mode::Wipe, Filesystem::Btrfs);
    e.o.nvram = false;
    e.f.paths.borrow_mut().clear();
    e.f.path(&e.o.root_image).path(&e.o.bm_image);
    std::fs::remove_file(e.t.0.join("work/root/boot/grub/grub.cfg")).unwrap();
    std::fs::write(e.t.0.join("work/root/etc/os-release"), "NAME=x\n").unwrap();
    run(&e).0.unwrap();
    assert!(e.f.ran("mkfs.btrfs -f -q -L SplashOS /dev/sda3"));
    assert!(e.f.ran(&format!("mount -t btrfs /dev/sda3 {}", e.t.path("work/root"))));
    assert!(!e.f.ran("efibootmgr"));
    // no grub.cfg / os-release fields: the defaults
    let entry = e.t.read("work/bm/loader/entries/splashos-0.0.1.conf");
    assert!(entry.starts_with("title   SplashOS\n"));
    assert!(entry.contains("options root=UUID=1111-root ro systemd.volatile=overlay quiet loglevel=3 vt.global_cursor_default=0 splashos.bootlogo rootfstype=btrfs\n"));
}

#[test]
fn alongside_windows_reuses_its_esp() {
    let e = env(Mode::Free, Filesystem::Bcachefs);
    add_free_parts(&e, false);
    let (r, out) = run(&e);
    r.unwrap();
    assert!(out.contains("PROGRESS 3 Creating partitions in the free space\n"));
    let f = &e.f;
    assert!(f.ran(&format!("mount -o ro /dev/sda1 {}", e.t.path("work/esp"))));
    assert!(f.ran(&format!("umount {}", e.t.path("work/esp"))));
    assert!(!f.ran("wipefs"));
    assert!(!f.ran("mkfs.vfat"));
    let script = &f.inputs.borrow()[0];
    assert!(script.starts_with("start=63121408, size=16777216, type=0FC63DAF"));
    assert!(!script.contains("label:"));
    assert!(f.ran("mkfs.ext4 -q -F -L SplashBootloader /dev/sda3"));
    assert!(f.ran("mkfs.bcachefs -f -L splashos-data /dev/sda6"));
    assert!(f.ran("efibootmgr -q --create --disk /dev/sda --part 1 "));
}

#[test]
fn alongside_without_esp_creates_one() {
    let mut e = env(Mode::Free, Filesystem::Btrfs);
    e.f.first("lsblk -nrpo PATH,PARTTYPE /dev/sda", Out::ok("/dev/sda1 ebd0a0a2\n/dev/sda2 ebd0a0a2\n"));
    add_free_parts(&e, true);
    // the region the GUI saw, unaligned: aligned again
    e.o.free = Some((63121407, 146591745));
    run(&e).0.unwrap();
    assert!(e.f.inputs.borrow()[0].starts_with("start=63121408, size=1048576, type=C12A7328"));
    assert!(e.f.ran("mkfs.vfat -F 32 -n EFI /dev/sda3"));
    assert!(e.f.ran("mkfs.btrfs -f -q -L splashos-data /dev/sda7"));
    assert!(e.f.ran("efibootmgr -q --create --disk /dev/sda --part 3 "));
}

// ---------------------------------------------------------------------------
// checks
// ---------------------------------------------------------------------------
#[test]
fn check_failures() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.uid.set(1000);
    assert_eq!(err(&e), "must run as root");
    e.f.uid.set(0);

    e.f.blocks.borrow_mut().remove("/dev/sda");
    assert_eq!(err(&e), "no such disk: /dev/sda");
    e.f.block("/dev/sda");

    e.f.once("lsblk -dno TYPE", Out::ok("part\n"));
    assert_eq!(err(&e), "/dev/sda is not a whole disk");
    e.f.once("lsblk -dno TYPE", Out::ok("loop\n"));
    e.f.once("blockdev --getss", Out::ok("x"));
    assert_eq!(err(&e), "could not read the size of /dev/sda", "loop devices are fine");

    e.f.paths.borrow_mut().remove("/sys/firmware/efi");
    assert_eq!(err(&e), "this machine did not boot in UEFI mode; SplashOS needs UEFI");
    e.f.path("/sys/firmware/efi");

    e.f.paths.borrow_mut().remove(&e.o.root_image);
    assert_eq!(err(&e), format!("SplashOS image not found: {}", e.o.root_image));
    e.f.path(&e.o.root_image);
    e.f.paths.borrow_mut().remove(&e.o.bm_image);
    assert_eq!(err(&e), format!("boot manager image not found: {}", e.o.bm_image));
    e.f.path(&e.o.bm_image);

    e.f.commands.borrow_mut().remove("mkfs.bcachefs");
    assert_eq!(err(&e), "bcachefs cannot be used: mkfs.bcachefs is not on this installation medium");
    e.f.command("mkfs.bcachefs");

    e.f.once("findmnt -nro SOURCE /run/initramfs/live", Out::ok("/dev/sdx1"));
    e.f.once("lsblk -nrpso PATH,TYPE /dev/sdx1", Out::ok("/dev/sdx1 part\n/dev/sdx disk\n"));
    e.f.link("/dev/sda", "/dev/sdx");
    assert_eq!(err(&e), "/dev/sda is the installation medium");
    e.f.links.borrow_mut().clear();

    e.f.once("lsblk -nro MOUNTPOINTS", Out::ok("\n/mnt/windows\n"));
    assert_eq!(err(&e), "/dev/sda has mounted partitions; unmount them first");

    e.f.once("blockdev --getsize64", Out::ok(""));
    assert_eq!(err(&e), "could not read the size of /dev/sda");
    e.f.once("blockdev --getss", Out::ok("256"));
    assert_eq!(err(&e), "could not read the size of /dev/sda");
}

// ---------------------------------------------------------------------------
// partitioning
// ---------------------------------------------------------------------------
#[test]
fn wipe_failures() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.once("blockdev --getsize64", Out::ok(&(40 * GIB).to_string()));
    assert_eq!(err(&e), "/dev/sda is too small: 40 GiB, SplashOS needs 47 GiB");

    e.f.once("wipefs", Out::fail("wipefs: busy\n\n"));
    assert_eq!(err(&e), "could not wipe /dev/sda (wipefs: busy)");

    e.f.once("sfdisk -q --wipe", Out::fail(""));
    assert_eq!(err(&e), "sfdisk failed");

    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    assert_eq!(err(&e), "could not find the new partitions on /dev/sda");
    e.f.once("sfdisk -J", Out::fail("x"));
    assert_eq!(err(&e), "could not find the new partitions on /dev/sda");

    e.f.blocks.borrow_mut().remove("/dev/sda4");
    assert_eq!(err(&e), "partition /dev/sda4 did not appear");
    assert!(e.f.ran("partprobe /dev/sda"));
    e.f.block("/dev/sda4");

    e.f.once("partprobe", Out::fail("no"));
    run(&e).0.unwrap();
    assert!(e.f.ran("blockdev --rereadpt /dev/sda"));
}

#[test]
fn partition_node_wait_retries() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.blocks.borrow_mut().remove("/dev/sda5");
    let mut out = Vec::new();
    let mut i = Installer::new(&e.f, e.o.clone(), &mut out);
    i.tries = 2;
    let start = std::time::Instant::now();
    assert_eq!(i.partition(512, 100 * GIB).unwrap_err(), "partition /dev/sda5 did not appear");
    assert!(start.elapsed() >= std::time::Duration::from_millis(100));
}

#[test]
fn free_failures() {
    let e = env(Mode::Free, Filesystem::Bcachefs);
    e.f.once("sfdisk -J", Out::ok(r#"{"partitiontable": {"label": "dos", "partitions": []}}"#));
    assert_eq!(err(&e), "/dev/sda has no GPT partition table (free-space installs need GPT/UEFI)");

    let full = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 4095, "sectorsize": 512, "partitions": [{"node": "/dev/sda1", "start": 34, "size": 4062}]}}"#;
    e.f.once("sfdisk -J", Out::ok(full));
    assert_eq!(err(&e), "/dev/sda has no free space");

    let small = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 209715166, "sectorsize": 512, "partitions": [{"node": "/dev/sda1", "start": 2048, "size": 150000000}]}}"#;
    e.f.once("sfdisk -J", Out::ok(small));
    assert_eq!(err(&e), "not enough free space on /dev/sda: 28 GiB free, SplashOS needs 46 GiB");

    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    e.f.once("mount -o ro", Out::fail("bad fs"));
    assert_eq!(err(&e), "could not mount the EFI System Partition /dev/sda1");

    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    e.f.free.set(Some(10 * MIB));
    assert_eq!(err(&e), "the EFI System Partition /dev/sda1 is full (10 MiB free, need 64 MiB)");
    e.f.free.set(None);
    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    assert!(err(&e).contains("is full (0 MiB free"));
    e.f.free.set(Some(GIB));

    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    e.f.files.borrow_mut().remove("/sys/class/block/sda1/partition");
    assert_eq!(err(&e), "could not read the partition number of /dev/sda1");
    e.f.file("/sys/class/block/sda1/partition", "1");

    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    e.f.once("sfdisk -q --append", Out::fail("sfdisk: overlap"));
    assert_eq!(err(&e), "sfdisk could not add the partitions (sfdisk: overlap)");

    // after the append the table still shows only the old partitions
    assert_eq!(err(&e), "could not find the new partition at sector 63121408");
    // ... or cannot be read at all
    e.f.once("sfdisk -J", Out::ok(WINDOWS));
    e.f.once("sfdisk -J", Out::fail(""));
    assert_eq!(err(&e), "could not find the new partition at sector 63121408");

    // the GUI's region is gone (zero sectors)
    let mut e2 = env(Mode::Free, Filesystem::Bcachefs);
    e2.o.free = Some((1, 10));
    assert_eq!(err(&e2), "/dev/sda has no free space");
}

// ---------------------------------------------------------------------------
// formatting, copying, configuring, boot entry
// ---------------------------------------------------------------------------
#[test]
fn format_failures() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.once("mkfs.vfat", Out::fail("mkfs.fat: no"));
    assert_eq!(err(&e), "could not format the EFI System Partition (mkfs.fat: no)");
    e.f.once("mkfs.ext4", Out::fail(""));
    assert_eq!(err(&e), "could not format /dev/sda2");
    e.f.once("mkfs.bcachefs -f -L splashos-logs", Out::fail("bcachefs: error opening /dev/sda4"));
    assert_eq!(err(&e), "could not format /dev/sda4 as bcachefs (bcachefs: error opening /dev/sda4)");
}

#[test]
fn copy_failures() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.once("mount -t bcachefs", Out::fail("mount: unknown filesystem type 'bcachefs'"));
    assert_eq!(err(&e), "could not mount /dev/sda3 (mount: unknown filesystem type 'bcachefs')");
    e.f.once("sh -c", Out::fail("tar: write error"));
    assert_eq!(err(&e), format!("copying {} failed (tar: write error)", e.o.root_image));
    assert!(e.f.ran(&format!("umount -R {}", e.t.path("work/root"))), "cleaned up after the error");
    e.f.once("unsquashfs", Out::fail("FATAL ERROR: no space"));
    assert_eq!(err(&e), format!("unpacking {} failed (FATAL ERROR: no space)", e.o.bm_image));

    let mut e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.t.write("file", "");
    e.o.work = e.t.path("file/work");
    assert!(err(&e).starts_with(&format!("could not create {}/root: ", e.o.work)));
}

#[test]
fn configure_failures() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.once("blkid -s UUID", Out::ok(""));
    assert_eq!(err(&e), "could not read the new partition IDs");

    e.f.files.borrow_mut().remove("/proc/sys/kernel/random/uuid");
    assert_eq!(err(&e), "could not generate a machine ID");
    e.f.file("/proc/sys/kernel/random/uuid", "0b3c2f6e-7a51-4d27-9a43-0123456789ab");

    let t = &e.t;
    std::fs::rename(t.0.join("work/root/etc"), t.0.join("etc.bak")).unwrap();
    assert!(err(&e).starts_with("could not write the machine ID: "));
    std::fs::rename(t.0.join("etc.bak"), t.0.join("work/root/etc")).unwrap();

    std::fs::rename(t.0.join("work/root/boot/initramfs-7.1.8.img"), t.0.join("i.bak")).unwrap();
    assert_eq!(err(&e), "the SplashOS image has no kernel/initramfs in /boot");
    std::fs::rename(t.0.join("i.bak"), t.0.join("work/root/boot/initramfs-7.1.8.img")).unwrap();

    std::fs::rename(t.0.join("work/root/lib/modules"), t.0.join("m.bak")).unwrap();
    assert_eq!(err(&e), "the SplashOS image has no kernel/initramfs in /boot");
    std::fs::rename(t.0.join("m.bak"), t.0.join("work/root/lib/modules")).unwrap();

    std::fs::rename(t.0.join("work/bm/boot/vmlinuz-7.1.8"), t.0.join("k.bak")).unwrap();
    assert_eq!(err(&e), "the boot manager image has no kernel in /boot");
    std::fs::rename(t.0.join("k.bak"), t.0.join("work/bm/boot/vmlinuz-7.1.8")).unwrap();

    // grub.cfg is a directory: unreadable (defaults), and unwritable
    std::fs::rename(t.0.join("work/root/boot/grub/grub.cfg"), t.0.join("g.bak")).unwrap();
    std::fs::create_dir(t.0.join("work/root/boot/grub/grub.cfg")).unwrap();
    run(&e).0.unwrap();
    std::fs::remove_dir(t.0.join("work/root/boot/grub/grub.cfg")).unwrap();
    std::fs::rename(t.0.join("g.bak"), t.0.join("work/root/boot/grub/grub.cfg")).unwrap();

    // a grub.cfg with an empty linux line: defaults, and the line is kept
    t.write("work/root/boot/grub/grub.cfg", "linux\n");
    run(&e).0.unwrap();
    assert!(t.read("work/bm/loader/entries/splashos-dev-0.0.1.conf").contains("options root=UUID=1111-root ro systemd.volatile=overlay"));
    assert_eq!(t.read("work/root/boot/grub/grub.cfg"), "linux  root=UUID=1111-root rootfstype=bcachefs\n");
}

#[test]
fn write_failures_in_the_boot_manager() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    let t = &e.t;
    // a file where the kernel snapshot directory goes
    t.write("work/bm/boot/x", "");
    let snapshot = |what: &str| {
        let _ = std::fs::remove_dir_all(t.0.join("work/bm/splashos"));
        t.write("work/bm/splashos", what);
    };
    // remove_dir_all fails on a file: create_dir_all then fails too
    snapshot("file");
    assert!(err(&e).starts_with(&format!("could not create {}/bm/splashos/7.1.8: ", e.o.work)));
    std::fs::remove_file(t.0.join("work/bm/splashos")).unwrap();

    std::fs::rename(t.0.join("work/root/boot/vmlinuz-7.1.8-splashos"), t.0.join("v.bak")).unwrap();
    std::fs::create_dir(t.0.join("work/root/boot/vmlinuz-7.1.8-splashos")).unwrap();
    assert!(err(&e).starts_with(&format!("could not copy {}/boot/vmlinuz-7.1.8-splashos: ", e.t.path("work/root"))));
    std::fs::remove_dir(t.0.join("work/root/boot/vmlinuz-7.1.8-splashos")).unwrap();
    std::fs::rename(t.0.join("v.bak"), t.0.join("work/root/boot/vmlinuz-7.1.8-splashos")).unwrap();

    std::fs::rename(t.0.join("work/root/boot/initramfs-7.1.8.img"), t.0.join("i.bak")).unwrap();
    std::fs::create_dir(t.0.join("work/root/boot/initramfs-7.1.8.img")).unwrap();
    assert_eq!(err(&e), "the SplashOS image has no kernel/initramfs in /boot");
    std::fs::remove_dir(t.0.join("work/root/boot/initramfs-7.1.8.img")).unwrap();
    std::fs::rename(t.0.join("i.bak"), t.0.join("work/root/boot/initramfs-7.1.8.img")).unwrap();

    // the initramfs cannot be read; a boot entry cannot be written
    use std::os::unix::fs::PermissionsExt;
    let initrd = t.0.join("work/root/boot/initramfs-7.1.8.img");
    std::fs::set_permissions(&initrd, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&initrd).is_err() {
        // (root reads it anyway)
        assert!(err(&e).starts_with(&format!("could not copy {}/boot/initramfs-7.1.8.img: ", e.t.path("work/root"))));
    }
    std::fs::set_permissions(&initrd, std::fs::Permissions::from_mode(0o644)).unwrap();
    // remove_dir_all(loader) cannot remove a directory it cannot list
    let entries = t.0.join("work/bm/loader/entries");
    std::fs::create_dir_all(&entries).unwrap();
    std::fs::create_dir_all(entries.join("rescue.conf")).unwrap();
    std::fs::write(entries.join("rescue.conf/x"), "").unwrap();
    std::fs::set_permissions(entries.join("rescue.conf"), std::fs::Permissions::from_mode(0o500)).unwrap();
    let r = err(&e);
    std::fs::set_permissions(entries.join("rescue.conf"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r.starts_with(&format!("could not write {}/loader/entries/rescue.conf: ", e.t.path("work/bm"))), "{r}");
}

#[test]
fn grub_cfg_read_only() {
    use std::os::unix::fs::PermissionsExt;
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    let g = e.t.0.join("work/root/boot/grub/grub.cfg");
    std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&g).is_err() {
        assert!(err(&e).starts_with("could not update grub.cfg: "));
    }
}

#[test]
fn boot_manager_mount_fails() {
    let e = env(Mode::Wipe, Filesystem::Btrfs);
    e.f.once("mount -t ext4", Out::fail("wrong fs type"));
    assert_eq!(err(&e), "could not mount /dev/sda2 (wrong fs type)");
}

#[test]
fn every_option_needs_its_value() {
    for flag in ["--disk", "--mode", "--filesystem", "--free-start", "--free-sectors", "--root-image", "--bootmanager-image", "--work-dir"] {
        assert_eq!(parse_args(&args(flag)), Parsed::Bad(format!("{flag} needs a value")));
    }
}

#[test]
fn boot_entry_failures() {
    let e = env(Mode::Wipe, Filesystem::Bcachefs);
    e.f.once("mount /dev/sda1", Out::fail("no"));
    assert_eq!(err(&e), "could not mount the EFI System Partition");
    e.f.once("efibootmgr -q --create", Out::fail("efibootmgr: Could not set variable"));
    assert_eq!(err(&e), "could not create the firmware boot entry (efibootmgr) (efibootmgr: Could not set variable)");

    // a read-only "ESP": the directory cannot be created / the kernel copied
    let t = &e.t;
    std::fs::remove_dir_all(t.0.join("work/esp/EFI")).unwrap();
    t.write("work/esp/EFI", "");
    assert!(err(&e).starts_with("could not create \\EFI\\SplashOS: "));
    std::fs::remove_file(t.0.join("work/esp/EFI")).unwrap();
    std::fs::create_dir_all(t.0.join("work/esp/EFI/SplashOS/splashbm.efi")).unwrap();
    assert!(err(&e).starts_with("could not copy the boot manager to the ESP: "));
    std::fs::remove_dir(t.0.join("work/esp/EFI/SplashOS/splashbm.efi")).unwrap();
    std::fs::create_dir_all(t.0.join("work/esp/EFI/SplashOS/cmdline.txt")).unwrap();
    assert!(err(&e).starts_with("could not write cmdline.txt: "));
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
#[test]
fn kernel_params() {
    assert_eq!(set_param("ro quiet", "root", "UUID=1"), "root=UUID=1 ro quiet");
    assert_eq!(set_param("root=/dev/sda1 ro", "root", "UUID=1"), "root=UUID=1 ro");
    assert_eq!(set_param("ro rootfstype=ext4", "rootfstype", "btrfs"), "ro rootfstype=btrfs");
    assert_eq!(set_param("ro", "rootfstype", "btrfs"), "ro rootfstype=btrfs");
    assert_eq!(debug_opts("root=x ro quiet loglevel=3 vt.global_cursor_default=0 splashos.bootlogo"), "root=x ro systemd.show_status=1 systemd.debug-shell=1");
}

#[test]
fn release_fields() {
    let t = "NAME=\"Splash OS\"\nVERSION_ID=1.2\nEMPTY=\"\"\n";
    assert_eq!(os_release(t, "NAME").as_deref(), Some("Splash OS"));
    assert_eq!(os_release(t, "VERSION_ID").as_deref(), Some("1.2"));
    assert_eq!(os_release(t, "EMPTY"), None);
    assert_eq!(os_release(t, "VERSION"), None, "VERSION_ID is not VERSION");
}

#[test]
fn firmware_entries() {
    let list = "BootCurrent: 0001\nTimeout: 1 seconds\nBootOrder: 0004,0001\nBoot0001* Windows Boot Manager\tHD(1,GPT)\n\
                Boot0004* SplashOS\tHD(1,GPT)\nBoot0005* SplashOS Old  HD(1)\nBoot0006 SplashOS\nBootXYZW* SplashOS\nBoot1\n";
    assert_eq!(old_entries(list), ["0004", "0006"]);
}

#[test]
fn tool_complaints() {
    assert_eq!(why(&Out::fail("a\nlast\n\n")), " (last)");
    assert_eq!(why(&Out::fail("")), "");
    assert!(first_entry("/nonexistent", "").is_none());
}
