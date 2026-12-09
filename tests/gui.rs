//! End-to-end tests of the installer GUI: the real widgets and the real
//! backend protocol, driven like a user would (clicks, radio buttons, the
//! erase dialog), against a scripted system and stand-in backends (shell
//! scripts speaking the PROGRESS/ERROR/DONE protocol).
//!
//! GTK must own the main thread, so this is a `harness = false` test with
//! its own main(). It needs a display: `xvfb-run -a cargo test --test gui`
//! (scripts/test.sh does that).

use adw::prelude::*;
use gtk::glib;
use splash_installer::fs::Filesystem;
use splash_installer::gui::{self, backend_args, Config, State, Ui};
use splash_installer::layout::Mode;
use splash_installer::probe::Disk;
use splash_installer::sys::{FakeSys, Out};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

const LSBLK: &str = r#"{"blockdevices": [
  {"path": "/dev/nvme0n1", "size": 512110190592, "type": "disk", "model": "Samsung SSD 980 PRO 512GB", "tran": "nvme", "log-sec": 512,
   "pttype": "gpt", "children": [
     {"path": "/dev/nvme0n1p1", "type": "part", "parttype": "c12a7328-f81f-11d2-ba4b-00a0c93ec93b", "fstype": "vfat"},
     {"path": "/dev/nvme0n1p2", "type": "part", "fstype": "ntfs", "label": "Windows"}]},
  {"path": "/dev/sda", "size": 256060514304, "type": "disk", "model": "Data <disk>", "tran": "sata", "pttype": "gpt", "children": [
     {"path": "/dev/sda1", "type": "part", "fstype": "ext4"}]},
  {"path": "/dev/sdb", "size": 30752000000, "type": "disk", "model": "SanDisk", "tran": "usb", "rm": true, "pttype": "gpt", "children": [
     {"path": "/dev/sdb1", "type": "part", "fstype": "iso9660", "mountpoints": ["/run/initramfs/live"]}]},
  {"path": "/dev/sdc", "size": 256060514304, "type": "disk", "tran": "usb", "pttype": "gpt", "children": [
     {"path": "/dev/sdc1", "type": "part"}]},
  {"path": "/dev/vda", "size": 137438953472, "type": "disk", "tran": "virtio"},
  {"path": "/dev/vdb", "size": 10737418240, "type": "disk", "tran": "virtio"}
]}"#;

const NVME_TABLE: &str = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 1000215182, "sectorsize": 512, "partitions": [
    {"node": "/dev/nvme0n1p1", "start": 2048, "size": 204800}, {"node": "/dev/nvme0n1p2", "start": 206848, "size": 400000000}]}}"#;

const SDA_TABLE: &str = r#"{"partitiontable": {"label": "gpt", "firstlba": 34, "lastlba": 500118158, "sectorsize": 512, "partitions": [
    {"node": "/dev/sda1", "start": 2048, "size": 100000000}]}}"#;

struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Tmp {
        let p = std::env::temp_dir().join(format!("splash-installer-gui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }

    /// an executable shell script
    fn script(&self, name: &str, body: &str) -> String {
        let p = self.0.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sys(fs: &[&str]) -> Rc<FakeSys> {
    let f = FakeSys::new();
    f.path("/sys/firmware/efi");
    f.on("lsblk -J", Out::ok(LSBLK));
    f.on("sfdisk -J /dev/nvme0n1", Out::ok(NVME_TABLE));
    f.on("sfdisk -J /dev/sda", Out::ok(SDA_TABLE));
    f.on("sfdisk -J /dev/sdc", Out::ok(SDA_TABLE));
    f.on("findmnt -nro SOURCE /run/initramfs/live", Out::ok("/dev/sdb1\n"));
    f.on("lsblk -nrpso PATH,TYPE /dev/sdb1", Out::ok("/dev/sdb1 part\n/dev/sdb disk\n"));
    f.file("/proc/filesystems", "\tbtrfs\n\tbcachefs\n");
    for name in fs {
        f.command(&format!("mkfs.{name}"));
    }
    Rc::new(f)
}

fn config(sys: Rc<FakeSys>, backend: &str, tmp: &Tmp) -> Config {
    Config {
        sys,
        backend: backend.into(),
        backend_args: vec!["--no-nvram".into()],
        power: vec![tmp.script("power", &format!("echo \"$@\" >> {}", tmp.path("power.log")))],
    }
}

/// Let GTK run until `cond` holds.
fn spin(ui: &Ui, what: &str, cond: impl Fn(&Ui) -> bool) {
    let ctx = glib::MainContext::default();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        while ctx.iteration(false) {}
        if cond(ui) {
            return;
        }
        assert!(Instant::now() < end, "timed out waiting for {what} (page {})", ui.page_tag());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn spin_page(ui: &Ui, tag: &str) {
    spin(ui, tag, |u| u.page_tag() == tag);
}

fn rows(list: &impl IsA<gtk::Widget>) -> Vec<adw::ActionRow> {
    let mut out = Vec::new();
    let mut c = list.as_ref().first_child();
    while let Some(w) = c {
        if let Ok(r) = w.clone().downcast::<adw::ActionRow>() {
            out.push(r);
        }
        c = w.next_sibling();
    }
    out
}

fn pick_disk(ui: &Ui, path: &str) {
    let i = ui.state.borrow().disks.iter().position(|d| d.path == path).unwrap();
    ui.disk_checks.borrow()[i].set_active(true);
}

fn fs_check(ui: &Ui, f: Filesystem) -> (gtk::CheckButton, adw::ActionRow) {
    let (_, c, r) = ui.fs_checks.iter().find(|(x, _, _)| *x == f).unwrap();
    (c.clone(), r.clone())
}

fn summary(ui: &Ui) -> Vec<(String, String)> {
    ui.summary_rows.borrow().iter().map(|r| (r.title().to_string(), r.subtitle().unwrap_or_default().to_string())).collect()
}

fn respond(ui: &Ui, response: &str) {
    let d = ui.dialog.borrow_mut().take().expect("the erase dialog is open");
    d.emit_by_name::<()>("response", &[&response]);
    d.force_close();
}

const OK_BACKEND: &str = "echo \"$@\" > \"$(dirname \"$0\")/args\"
sleep 0.3
echo 'PROGRESS 6 Formatting'
echo 'mkfs output' >&2
echo 'PROGRESS 50 Copying SplashOS'
echo 'PROGRESS 100 Done'
echo DONE";

// ---------------------------------------------------------------------------
// scenarios
// ---------------------------------------------------------------------------

/// Erase an empty disk with the default file system; the medium and a
/// too-small disk cannot be picked.
fn erase_with_bcachefs(app: &adw::Application, tmp: &Tmp) {
    let backend = tmp.script("ok", OK_BACKEND);
    let ui = gui::build(app, config(sys(&["bcachefs", "btrfs"]), &backend, tmp));
    assert_eq!(ui.page_tag(), "welcome");
    assert!(ui.start.parent().is_some());
    ui.start.emit_clicked();
    spin_page(&ui, "disk");

    let list = rows(&ui.disk_list);
    assert_eq!(list.len(), 6);
    let sub = |i: usize| list[i].subtitle().unwrap().to_string();
    assert_eq!(sub(0), "477 GiB (512 GB)  ·  NVME  ·  /dev/nvme0n1  ·  Windows");
    assert_eq!(list[1].title(), "Data &lt;disk&gt;", "markup is escaped");
    assert!(!list[2].is_sensitive());
    assert_eq!(sub(2), "29 GiB (31 GB)  ·  /dev/sdb  ·  This is the installation medium");
    assert_eq!(sub(4), "128 GiB (137 GB)  ·  VIRTIO  ·  /dev/vda  ·  Empty");
    assert!(!list[5].is_sensitive());
    assert_eq!(sub(5), "10 GiB (11 GB)  ·  /dev/vdb  ·  Too small: SplashOS needs 47 GiB");
    assert!(!ui.disk_next.is_sensitive());

    // an unrecognised partition: "the existing systems" stay
    pick_disk(&ui, "/dev/sdc");
    ui.disk_next.emit_clicked();
    spin_page(&ui, "mode");
    assert!(ui.mode_free_row.subtitle().unwrap().ends_with("; the existing systems stay untouched and selectable in the boot manager"));
    ui.nav.pop();
    spin_page(&ui, "disk");
    // another disk: the first one is deselected
    pick_disk(&ui, "/dev/vda");
    assert_eq!(ui.state.borrow().disk.as_ref().unwrap().path, "/dev/vda");
    assert!(ui.disk_next.is_sensitive());
    ui.disk_next.emit_clicked();
    spin_page(&ui, "mode");
    assert!(!ui.mode_free_row.is_sensitive());
    assert_eq!(ui.mode_free_row.subtitle().unwrap(), "The disk is empty");
    assert_eq!(ui.mode_wipe_row.subtitle().unwrap(), "/dev/vda will be set up for SplashOS");
    assert!(ui.mode_wipe.is_active());
    let (bc, bc_row) = fs_check(&ui, Filesystem::Bcachefs);
    assert!(bc.is_active(), "bcachefs is the default");
    assert!(bc_row.subtitle().unwrap().ends_with("(recommended)"));
    assert!(fs_check(&ui, Filesystem::Btrfs).1.is_sensitive());
    assert!(ui.mode_next.is_sensitive());
    ui.mode_next.emit_clicked();
    spin_page(&ui, "confirm");

    let s = summary(&ui);
    assert_eq!(s[0], ("Disk".into(), "/dev/vda (128 GiB (137 GB), /dev/vda)".into()));
    assert_eq!(s[1].1, "Erase the whole disk");
    assert!(s[2].1.contains("Boot Manager 8 GiB (ext4)") && s[2].1.ends_with("Data: the rest (bcachefs)"));
    assert_eq!(s[3], ("File System".into(), "bcachefs for SplashOS, logs and data".into()));
    assert_eq!(ui.install_btn.label().unwrap(), "Erase Disk and Install");
    assert!(ui.install_btn.has_css_class("destructive-action"));

    // the erase dialog: cancel keeps everything as it is
    ui.install_btn.emit_clicked();
    respond(&ui, "cancel");
    spin(&ui, "nothing", |_| true);
    assert_eq!(ui.page_tag(), "confirm");
    ui.install_btn.emit_clicked();
    respond(&ui, "erase");
    spin(&ui, "the progress page", |u| u.page_tag() == "progress" || u.page_tag() == "done");
    spin_page(&ui, "done");
    assert_eq!(ui.progress.fraction(), 1.0);
    assert_eq!(ui.progress_label.label(), "Done");
    assert_eq!(tmp.read("args"), "--disk /dev/vda --mode wipe --filesystem bcachefs --yes --no-nvram\n");

    // restart: the button and the power menu
    ui.end_button.borrow().clone().unwrap().emit_clicked();
    WidgetExt::activate_action(&ui.window, "win.restart", None).unwrap();
    WidgetExt::activate_action(&ui.window, "win.poweroff", None).unwrap();
    spin(&ui, "the power commands", |_| tmp.read("power.log").lines().count() == 3);
    let mut calls: Vec<String> = tmp.read("power.log").lines().map(String::from).collect();
    calls.sort(); // three processes: any order
    assert_eq!(calls, ["poweroff", "reboot", "reboot"]);
    ui.window.destroy();
}

/// Alongside Windows; this medium has no mkfs.bcachefs, so Btrfs is
/// chosen; the backend fails and the user starts over.
fn alongside_with_btrfs_fails(app: &adw::Application, tmp: &Tmp) {
    let backend = tmp.script(
        "fail",
        "echo \"$@\" > \"$(dirname \"$0\")/args\"
for i in $(seq 50); do echo \"log $i\" >&2; done
echo 'not protocol'
echo 'PROGRESS 3 Creating partitions in the free space'
echo 'ERROR sfdisk could not add the partitions'
exit 1",
    );
    let ui = gui::build(app, config(sys(&["btrfs"]), &backend, tmp));
    ui.start.emit_clicked();
    spin_page(&ui, "disk");
    pick_disk(&ui, "/dev/nvme0n1");
    ui.disk_next.emit_clicked();
    spin_page(&ui, "mode");
    assert!(ui.mode_free.is_active(), "alongside is the default when it fits");
    assert_eq!(
        ui.mode_free_row.subtitle().unwrap(),
        "Uses 286 GiB of free space; Windows stay untouched and selectable in the boot manager"
    );
    assert_eq!(ui.mode_wipe_row.subtitle().unwrap(), "Everything on Samsung SSD 980 PRO 512GB (Windows) will be deleted");
    let (bc, bc_row) = fs_check(&ui, Filesystem::Bcachefs);
    assert!(!bc_row.is_sensitive() && !bc.is_active());
    assert_eq!(bc_row.subtitle().unwrap(), "mkfs.bcachefs is not on this installation medium");
    let (bt, bt_row) = fs_check(&ui, Filesystem::Btrfs);
    assert!(bt.is_active());
    assert!(!bt_row.subtitle().unwrap().contains("recommended"));
    ui.mode_next.emit_clicked();
    spin_page(&ui, "confirm");
    let s = summary(&ui);
    assert_eq!(s[1].1, "Alongside, in 286 GiB of free space");
    assert_eq!(s[2], ("EFI".into(), "The disk's existing EFI System Partition".into()));
    assert_eq!(s[3].1, "Btrfs for SplashOS, logs and data");
    assert_eq!(ui.install_btn.label().unwrap(), "Install");
    assert!(ui.install_btn.has_css_class("suggested-action"));

    // going back and forth rebuilds the summary
    gui::fill_summary(&ui);
    assert_eq!(ui.summary_rows.borrow().len(), 5);

    ui.install_btn.emit_clicked(); // no dialog: nothing is erased
    assert!(ui.dialog.borrow().is_none());
    spin_page(&ui, "failed");
    assert_eq!(
        tmp.read("args"),
        "--disk /dev/nvme0n1 --mode free --filesystem btrfs --yes --free-start 400207872 --free-sectors 600006656 --no-nvram\n"
    );
    assert_eq!(ui.error_label.borrow().as_deref(), Some("sfdisk could not add the partitions"));
    ui.end_button.borrow().clone().unwrap().emit_clicked();
    spin_page(&ui, "welcome");
    assert!(ui.error_label.borrow().is_none());
    assert_eq!(ui.state.borrow().disks.len(), 6, "Start Over rescans");
    ui.window.destroy();
}

/// A disk without an ESP, erased; then a backend that dies silently, one
/// that forgets DONE and one that cannot be started.
fn backend_failures(app: &adw::Application, tmp: &Tmp) {
    for (name, body, error) in [
        ("crash", "exit 1", "The installer stopped unexpectedly."),
        ("nodone", "echo 'PROGRESS 100 Done'", "The installer stopped unexpectedly."),
    ] {
        let backend = tmp.script(name, body);
        let ui = gui::build(app, config(sys(&["bcachefs"]), &backend, tmp));
        ui.start.emit_clicked();
        spin_page(&ui, "disk");
        pick_disk(&ui, "/dev/sda");
        ui.disk_next.emit_clicked();
        spin_page(&ui, "mode");
        assert!(ui.mode_free.is_active());
        ui.mode_wipe.set_active(true);
        ui.mode_next.emit_clicked();
        spin_page(&ui, "confirm");
        assert_eq!(summary(&ui)[1].1, "Erase the whole disk");
        ui.install_btn.emit_clicked();
        respond(&ui, "erase");
        spin_page(&ui, "failed");
        assert_eq!(ui.error_label.borrow().clone().unwrap_or_else(|| error.to_string()), error);
        ui.window.destroy();
    }

    let ui = gui::build(app, config(sys(&["bcachefs"]), &tmp.path("no-such-backend"), tmp));
    ui.start.emit_clicked();
    spin_page(&ui, "disk");
    pick_disk(&ui, "/dev/sda");
    ui.disk_next.emit_clicked();
    spin_page(&ui, "mode");
    ui.mode_next.emit_clicked();
    spin_page(&ui, "confirm");
    // alongside on a disk without ESP
    assert_eq!(summary(&ui)[2], ("EFI".into(), "A new 512 MiB EFI System Partition".into()));
    ui.install_btn.emit_clicked();
    spin_page(&ui, "failed");
    assert!(ui.error_label.borrow().as_deref().unwrap().starts_with(&format!("Could not start {}: ", tmp.path("no-such-backend"))));
    ui.window.destroy();
}

/// No file system can be created: no way forward. No disks at all. No UEFI.
fn dead_ends(app: &adw::Application, tmp: &Tmp) {
    let ui = gui::build(app, config(sys(&[]), "true", tmp));
    // nothing chosen yet: these do nothing
    gui::update_modes(&ui);
    gui::fill_summary(&ui);
    ui.install_btn.emit_clicked();
    assert!(ui.summary_rows.borrow().is_empty());
    ui.start.emit_clicked();
    spin_page(&ui, "disk");
    pick_disk(&ui, "/dev/vda");
    ui.disk_next.emit_clicked();
    spin_page(&ui, "mode");
    assert!(!ui.mode_next.is_sensitive());
    assert_eq!(ui.fs_group.description().unwrap(), "This installation medium cannot create any supported file system.");
    ui.window.destroy();

    let f = FakeSys::new();
    f.path("/sys/firmware/efi");
    f.on("lsblk -J", Out::ok(r#"{"blockdevices": []}"#));
    let ui = gui::build(app, config(Rc::new(f), "true", tmp));
    ui.start.emit_clicked();
    spin_page(&ui, "disk");
    let list = rows(&ui.disk_list);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].title(), "No disks found");
    ui.rescan.emit_clicked();
    assert_eq!(rows(&ui.disk_list).len(), 1);
    ui.window.destroy();

    let mut cfg = config(Rc::new(FakeSys::new()), "true", tmp);
    cfg.power.clear();
    let ui = gui::build(app, cfg);
    assert!(ui.start.parent().is_none(), "no way to start without UEFI");
    WidgetExt::activate_action(&ui.window, "win.poweroff", None).unwrap(); // no power command: nothing happens
    ui.window.destroy();
}

fn configuration() {
    let f = Rc::new(FakeSys::new());
    let c = Config::from_env(f.clone());
    assert_eq!((c.backend.as_str(), c.backend_args.len(), c.power.as_slice()), ("splashos-install", 0, ["systemctl".to_string()].as_slice()));
    f.set_env("SPLASH_INSTALLER_NO_NVRAM", "1")
        .set_env("SPLASH_INSTALLER_ROOT_IMAGE", "/r.img")
        .set_env("SPLASH_INSTALLER_BM_IMAGE", "/b.img")
        .set_env("SPLASH_INSTALLER_BACKEND", "/x/backend")
        .set_env("SPLASH_INSTALLER_POWER", "echo power");
    let c = Config::from_env(f);
    assert_eq!(c.backend, "/x/backend");
    assert_eq!(c.backend_args, ["--no-nvram", "--root-image", "/r.img", "--bootmanager-image", "/b.img"]);
    assert_eq!(c.power, ["echo", "power"]);

    // alongside without a known region: the backend picks the largest
    let disk = Disk {
        path: "/dev/sda".into(),
        model: String::new(),
        size: 0,
        transport: String::new(),
        removable: false,
        gpt: true,
        partitions: 1,
        contents: Vec::new(),
        has_esp: true,
        free: None,
        sector: 512,
        live: false,
        in_use: false,
    };
    let st = State { disks: Vec::new(), disk: Some(disk), mode: Mode::Free, fs: Filesystem::Btrfs };
    assert_eq!(backend_args(&st, &[]).join(" "), "--disk /dev/sda --mode free --filesystem btrfs --yes");
}

/// The binary itself: --probe, and a clean exit on SIGTERM.
fn binary(tmp: &Tmp) {
    let bin = env!("CARGO_BIN_EXE_splash-installer");
    let out = std::process::Command::new(bin).arg("--probe").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("\nbcachefs: "));

    let mut child = std::process::Command::new(bin)
        .env("SPLASH_INSTALLER_NO_NVRAM", "1")
        .env("SPLASH_INSTALLER_BACKEND", tmp.path("none"))
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "the GUI keeps running");
    // SAFETY: plain kill(2) on our own child
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert!(child.wait().unwrap().success(), "SIGTERM quits cleanly");
}

fn main() {
    // only ever the virtual display: with WAYLAND_DISPLAY set GTK would
    // open the test windows on the developer's real desktop
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::set_var("GDK_BACKEND", "x11");
    gtk::init().expect("the GUI tests need a display: run them under xvfb-run -a");
    adw::init().unwrap();
    let tmp = Tmp::new();
    configuration();
    binary(&tmp);

    let app = adw::Application::builder()
        .application_id("com.splashos.InstallerTest")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let failed = Rc::new(std::cell::Cell::new(true));
    let f = failed.clone();
    app.connect_activate(move |app| {
        let hold = app.hold();
        let tmp = Tmp::new();
        type Scenario = fn(&adw::Application, &Tmp);
        let scenarios: [(&str, Scenario); 4] = [
            ("erase with bcachefs", erase_with_bcachefs),
            ("alongside with btrfs, backend error", alongside_with_btrfs_fails),
            ("backend failures", backend_failures),
            ("dead ends", dead_ends),
        ];
        for (name, s) in scenarios {
            eprintln!("gui: {name}");
            s(app, &tmp);
        }
        f.set(false);
        drop(hold);
        app.quit();
    });
    app.run_with_args::<&str>(&[]);
    assert!(!failed.get(), "a scenario did not finish");
    eprintln!("gui: all scenarios passed");
}
