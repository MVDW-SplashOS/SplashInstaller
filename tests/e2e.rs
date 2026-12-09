//! Real installs: the `splashos-install` binary as root on loop devices,
//! with the real sfdisk, mkfs.*, mount, tar and unsquashfs, followed by a
//! look at what landed on the disk (labels, file systems, boot entries).
//!
//! They need root (through sudo) and are skipped unless
//! `SPLASH_INSTALLER_E2E=1`; scripts/test.sh sets it. A file system the
//! host cannot create or mount (no mkfs.bcachefs, no module) is skipped
//! with a note.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_splashos-install");
const PROBE: &str = env!("CARGO_BIN_EXE_splash-installer");
const GIB: u64 = 1 << 30;

fn enabled(name: &str) -> bool {
    let on = std::env::var("SPLASH_INSTALLER_E2E").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("{name}: skipped (set SPLASH_INSTALLER_E2E=1, needs sudo)");
    }
    on
}

fn sudo(args: &[&str]) -> Output {
    Command::new("sudo").args(args).stdin(std::process::Stdio::null()).output().expect("sudo")
}

/// `splash-installer --probe` as root (with the coverage profile passed on)
fn probe() -> String {
    let profile = std::env::var("LLVM_PROFILE_FILE").map(|p| format!("LLVM_PROFILE_FILE={p}")).unwrap_or_else(|_| "X=".into());
    let out = sudo_ok(&["env", &profile, "SPLASH_INSTALLER_SHOW_LOOP=1", PROBE, "--probe"]);
    fix_profile_owner();
    out
}

fn sudo_ok(args: &[&str]) -> String {
    let o = sudo(args);
    assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Can the host create and mount this file system?
fn host_has(fs: &str) -> bool {
    let mkfs = sudo(&["sh", "-c", &format!("command -v mkfs.{fs}")]).status.success();
    let kernel = std::fs::read_to_string("/proc/filesystems").unwrap_or_default().lines().any(|l| l.ends_with(fs))
        || sudo(&["modprobe", "-q", fs]).status.success();
    mkfs && kernel
}

/// A scratch directory under target/ (sparse disk images need a real disk).
struct Scratch {
    dir: PathBuf,
    loops: Vec<String>,
    mounts: Vec<String>,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{name}"));
        sudo(&["rm", "-rf", dir.to_str().unwrap()]);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch { dir, loops: Vec::new(), mounts: Vec::new() }
    }

    fn path(&self, sub: &str) -> String {
        self.dir.join(sub).to_string_lossy().into_owned()
    }

    fn write(&self, sub: &str, text: &str) {
        let p = self.dir.join(sub);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A sparse disk image attached to a loop device with partition scanning.
    fn disk(&mut self, name: &str, size: u64) -> String {
        let img = self.path(name);
        std::fs::File::create(&img).unwrap().set_len(size).unwrap();
        let dev = sudo_ok(&["losetup", "-fP", "--show", &img]).trim().to_string();
        self.loops.push(dev.clone());
        dev
    }

    fn mount(&mut self, dev: &str, dir: &str, opts: &[&str]) {
        sudo_ok(&["mkdir", "-p", dir]);
        let mut a = vec!["mount"];
        a.extend(opts);
        a.extend([dev, dir]);
        sudo_ok(&a);
        self.mounts.push(dir.to_string());
    }

    /// The SplashOS root and boot manager images, as the build makes them.
    fn images(&self) -> (String, String, String) {
        self.write("root/boot/vmlinuz-7.1.8-splashos-13.1-systemd", "splashos kernel");
        self.write("root/boot/initramfs-7.1.8.img", "splashos initrd");
        self.write("root/lib/modules/7.1.8/modules.dep", "");
        self.write("root/etc/os-release", "NAME=\"SplashOS\"\nVERSION_ID=\"dev-0.0.1\"\nPRETTY_NAME=\"SplashOS DEV-0.0.1 (Kokomi)\"\n");
        self.write("root/etc/machine-id", "build-machine\n");
        self.write(
            "root/boot/grub/grub.cfg",
            "menuentry \"SplashOS\" {\n    linux /boot/vmlinuz-7.1.8-splashos-13.1-systemd root=UUID=build ro systemd.volatile=overlay quiet loglevel=3 vt.global_cursor_default=0 splashos.bootlogo\n}\n",
        );
        self.write("root/usr/bin/splash", "#!/bin/sh\n");
        self.write("bm/boot/vmlinuz-7.1.8", "boot manager kernel");
        self.write("bm/sbin/init", "#!/bin/sh\n");
        let sqfs = |src: &str, dst: &str| {
            let o = Command::new("mksquashfs").args([&self.path(src), &self.path(dst), "-noappend", "-quiet", "-no-progress", "-all-root"]).output().unwrap();
            assert!(o.status.success(), "mksquashfs: {}", String::from_utf8_lossy(&o.stderr));
        };
        sqfs("root", "root.sqfs");
        sqfs("bm", "bm.sqfs");
        (self.path("root"), self.path("root.sqfs"), self.path("bm.sqfs"))
    }

    /// Run the backend as root; collects its coverage profile when built
    /// for cargo llvm-cov.
    fn install(&self, args: &[&str]) -> (bool, String) {
        let mut a: Vec<String> = vec!["env".into()];
        if let Ok(p) = std::env::var("LLVM_PROFILE_FILE") {
            a.push(format!("LLVM_PROFILE_FILE={p}"));
        }
        a.push(BIN.into());
        a.extend(args.iter().map(|s| s.to_string()));
        a.extend(["--no-nvram".into(), "--yes".into(), "--work-dir".into(), self.path("work")]);
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        let o = sudo(&a);
        fix_profile_owner();
        eprint!("{}", String::from_utf8_lossy(&o.stderr));
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned())
    }

    fn blkid(&self, dev: &str, tag: &str) -> String {
        sudo_ok(&["blkid", "-p", "-s", tag, "-o", "value", dev]).trim().to_string()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for m in self.mounts.iter().rev() {
            sudo(&["umount", "-R", m]);
        }
        for l in &self.loops {
            sudo(&["losetup", "-d", l]);
        }
        sudo(&["rm", "-rf", self.dir.to_str().unwrap()]);
    }
}

/// Profiles written by root must stay removable by `cargo llvm-cov clean`.
fn fix_profile_owner() {
    if let Ok(p) = std::env::var("LLVM_PROFILE_FILE") {
        let dir = Path::new(&p).parent().unwrap().to_string_lossy().into_owned();
        let me = format!("{}:{}", unsafe { libc::getuid() }, unsafe { libc::getgid() });
        sudo(&["chown", "-R", &me, &dir]);
    }
}

fn part(disk: &str, n: u32) -> String {
    format!("{disk}p{n}")
}

/// What every successful install leaves behind.
fn check_install(s: &mut Scratch, disk: &str, fs: &str, nums: [u32; 5], new_esp: bool) {
    let [esp, bm, root, logs, data] = nums.map(|n| part(disk, n));
    for (dev, label, ty) in [
        (&bm, "SplashBootloader", "ext4"),
        (&root, "SplashOS", fs),
        (&logs, "splashos-logs", fs),
        (&data, "splashos-data", fs),
    ] {
        assert_eq!(s.blkid(dev, "TYPE"), ty, "{dev}");
        assert_eq!(s.blkid(dev, "LABEL"), label, "{dev}");
    }
    assert_eq!(s.blkid(&esp, "TYPE"), "vfat");
    if new_esp {
        assert_eq!(s.blkid(&esp, "LABEL"), "EFI");
    }
    let root_uuid = s.blkid(&root, "UUID");
    let bm_partuuid = s.blkid(&bm, "PART_ENTRY_UUID");

    let m = s.path("check");
    s.mount(&root, &format!("{m}/root"), &["-o", "ro"]);
    s.mount(&bm, &format!("{m}/bm"), &["-o", "ro"]);
    s.mount(&esp, &format!("{m}/esp"), &["-o", "ro"]);
    let read = |p: &str| sudo_ok(&["cat", &format!("{m}/{p}")]);
    assert_eq!(read("root/usr/bin/splash"), "#!/bin/sh\n", "the image was copied");
    let mid = read("root/etc/machine-id");
    assert!(mid.len() == 33 && mid != "build-machine\n", "a machine ID of its own: {mid:?}");
    let entry = read("bm/loader/entries/splashos-dev-0.0.1.conf");
    assert!(
        entry.contains(&format!(
            "options root=UUID={root_uuid} ro systemd.volatile=overlay quiet loglevel=3 vt.global_cursor_default=0 splashos.bootlogo rootfstype={fs}\n"
        )),
        "{entry}"
    );
    assert!(read("root/boot/grub/grub.cfg").contains(&format!("root=UUID={root_uuid} ro")));
    assert_eq!(read("bm/splashos/7.1.8/linux"), "splashos kernel");
    assert_eq!(read("bm/splashos/7.1.8/initrd"), "splashos initrd");
    assert!(read("bm/loader/entries/rescue.conf").contains(&format!("root=PARTUUID={bm_partuuid}")));
    assert_eq!(read("esp/EFI/SplashOS/splashbm.efi"), "boot manager kernel");
    assert!(read("esp/EFI/SplashOS/cmdline.txt").starts_with(&format!("root=PARTUUID={bm_partuuid} ro rootwait")));
    for dir in ["esp", "bm", "root"] {
        sudo(&["umount", &format!("{m}/{dir}")]);
    }
    s.mounts.clear();
}

fn erase(fs: &str, squashfs_root: bool) {
    let mut s = Scratch::new(&format!("erase-{fs}"));
    let (root_dir, root_sqfs, bm) = s.images();
    let disk = s.disk("disk.img", 48 * GIB);
    let root = if squashfs_root { root_sqfs } else { root_dir };
    let (ok, out) = s.install(&["--disk", &disk, "--mode", "wipe", "--filesystem", fs, "--root-image", &root, "--bootmanager-image", &bm]);
    assert!(ok, "{out}");
    assert!(out.ends_with("PROGRESS 100 Done\nDONE\n"), "{out}");
    let table = sudo_ok(&["sfdisk", "-d", &disk]);
    assert!(table.contains("label: gpt"));
    assert_eq!(table.matches("name=\"SplashOS").count(), 4, "{table}");
    check_install(&mut s, &disk, fs, [1, 2, 3, 4, 5], true);
}

#[test]
fn erase_btrfs_from_directories() {
    if enabled("erase_btrfs_from_directories") {
        assert!(host_has("btrfs"), "the e2e tests need btrfs-progs and the btrfs module");
        erase("btrfs", false);
    }
}

#[test]
fn erase_btrfs_from_squashfs() {
    if enabled("erase_btrfs_from_squashfs") {
        erase("btrfs", true);
    }
}

#[test]
fn erase_bcachefs() {
    if !enabled("erase_bcachefs") {
        return;
    }
    if !host_has("bcachefs") {
        eprintln!("erase_bcachefs: skipped (no mkfs.bcachefs or bcachefs module on this host)");
        return;
    }
    erase("bcachefs", true);
}

/// Next to "Windows": the existing ESP is reused, the NTFS stand-in and
/// everything before the free space stays byte for byte.
#[test]
fn alongside_existing_system() {
    if !enabled("alongside_existing_system") {
        return;
    }
    let mut s = Scratch::new("alongside");
    let (root, _, bm) = s.images();
    let disk = s.disk("disk.img", 64 * GIB);
    let layout = "label: gpt\nsize=200MiB, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"EFI system partition\"\n\
                  size=12GiB, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"Basic data partition\"\n";
    let o = Command::new("sudo").args(["sfdisk", "-q", &disk]).stdin(std::process::Stdio::piped()).spawn().and_then(|mut c| {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(layout.as_bytes())?;
        c.wait()
    });
    assert!(o.unwrap().success());
    sudo_ok(&["partprobe", &disk]);
    sudo_ok(&["udevadm", "settle"]);
    sudo_ok(&["mkfs.vfat", "-F", "32", "-n", "SYSTEM", &part(&disk, 1)]);
    sudo_ok(&["sh", "-c", &format!("printf 'WINDOWS-DATA' | dd of={} bs=1M conv=notrunc status=none", part(&disk, 2))]);
    let esp_dir = s.path("winesp");
    s.mount(&part(&disk, 1), &esp_dir, &[]);
    sudo_ok(&["mkdir", "-p", &format!("{esp_dir}/EFI/Microsoft/Boot")]);
    sudo_ok(&["cp", "/proc/version", &format!("{esp_dir}/EFI/Microsoft/Boot/bootmgfw.efi")]);
    sudo_ok(&["umount", &esp_dir]);
    s.mounts.clear();

    // what the GUI sees
    let probe = probe();
    let me = probe.split(&format!("{disk}  {disk}\n")).nth(1).expect("the loop disk is listed");
    assert!(me.starts_with("  64 GiB (69 GB)  ·  "), "{probe}");
    assert!(me.contains("  alongside: yes, 52 GiB free\n"), "{probe}");

    let (ok, out) = s.install(&["--disk", &disk, "--mode", "free", "--filesystem", "btrfs", "--root-image", &root, "--bootmanager-image", &bm]);
    assert!(ok, "{out}");
    assert!(out.contains("PROGRESS 3 Creating partitions in the free space\n"));
    check_install(&mut s, &disk, "btrfs", [1, 3, 4, 5, 6], false);
    assert_eq!(s.blkid(&part(&disk, 1), "LABEL"), "SYSTEM", "the existing ESP is reused, not formatted");
    let head = sudo_ok(&["dd", &format!("if={}", part(&disk, 2)), "bs=12", "count=1", "status=none"]);
    assert_eq!(head, "WINDOWS-DATA");
    let m = s.path("esp2");
    s.mount(&part(&disk, 1), &m, &["-o", "ro"]);
    assert!(sudo(&["test", "-f", &format!("{m}/EFI/Microsoft/Boot/bootmgfw.efi")]).status.success());
    assert!(sudo(&["test", "-f", &format!("{m}/EFI/SplashOS/splashbm.efi")]).status.success());
}

/// The live medium, a mounted disk, a too-small disk: refused before
/// anything is written.
#[test]
fn refusals() {
    if !enabled("refusals") {
        return;
    }
    let mut s = Scratch::new("refusals");
    let (root, _, bm) = s.images();
    let args = |disk: &str| -> Vec<String> {
        ["--disk", disk, "--mode", "wipe", "--filesystem", "btrfs", "--root-image", &root, "--bootmanager-image", &bm].iter().map(|x| x.to_string()).collect()
    };
    let run = |s: &Scratch, disk: &str| {
        let a = args(disk);
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        s.install(&a)
    };

    // too small
    let small = s.disk("small.img", 20 * GIB);
    let (ok, out) = run(&s, &small);
    assert!(!ok);
    assert!(out.ends_with(&format!("ERROR {small} is too small: 20 GiB, SplashOS needs 47 GiB\n")), "{out}");

    // mounted
    let busy = s.disk("busy.img", 48 * GIB);
    sudo_ok(&["sh", "-c", &format!("echo 'type=83' | sfdisk -q {busy} && partprobe {busy} && udevadm settle && mkfs.ext4 -q {}", part(&busy, 1))]);
    let dir = s.path("busy-mnt");
    s.mount(&part(&busy, 1), &dir, &[]);
    let (ok, out) = run(&s, &busy);
    assert!(!ok);
    assert_eq!(out, format!("ERROR {busy} has mounted partitions; unmount them first\n"));
    sudo_ok(&["umount", &dir]);
    s.mounts.clear();

    // the installation medium: an ISO-like file system on a stick,
    // mounted where dracut's dmsquash-live puts it
    let stick = s.disk("stick.img", 48 * GIB);
    sudo_ok(&["sh", "-c", &format!("echo 'type=83' | sfdisk -q {stick} && partprobe {stick} && udevadm settle && mkfs.ext4 -q -L SPLASHOS_TEST {}", part(&stick, 1))]);
    let live = "/run/initramfs/live";
    let had_live = Path::new(live).exists();
    if had_live {
        eprintln!("refusals: {live} exists on this host; medium check skipped");
    } else {
        s.mount(&part(&stick, 1), live, &["-o", "ro"]);
        let probe = probe();
        assert!(probe.contains(&format!("{stick}  {stick}\n  48 GiB (52 GB)  ·  {stick}  ·  SplashOS\n  not usable: This is the installation medium\n")), "{probe}");
        // (the host disk holding stick.img shows up too: the loop's backing file)
        assert!(probe.lines().any(|l| l.starts_with("installation medium: ") && l.contains(&stick)), "{probe}");
        let (ok, out) = run(&s, &stick);
        assert!(!ok);
        assert_eq!(out, format!("ERROR {stick} is the installation medium\n"));
        sudo(&["umount", live]);
        s.mounts.clear();
        sudo(&["rmdir", live, "/run/initramfs"]);
    }
    assert!(!String::from_utf8_lossy(&sudo(&["sfdisk", "-d", &small]).stdout).contains("SplashOS"), "nothing was written");
}
