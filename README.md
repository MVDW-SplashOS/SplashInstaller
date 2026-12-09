# SplashInstaller

The SplashOS installer: a libadwaita app that the live ISO shows fullscreen
(cage) instead of the login screen. It installs SplashOS together with the
Splash Boot Manager, which becomes the machine's default boot entry (GRUB,
Windows Boot Manager, ... stay bootable from the boot manager's menu).

## Flow

1. **Welcome** - checks that the machine booted in UEFI mode
2. **Disk** - every disk with its size, bus and what is on it (Windows,
   Linux, ...); the installation medium and disks that are too small are
   greyed out
3. **Installation type**
   - *Erase disk and install SplashOS* - a new GPT on the whole disk
   - *Install SplashOS alongside* - into the largest unpartitioned region of
     a GPT disk, reusing its EFI System Partition (a 512 MiB one is created
     when there is none). Existing partitions are not touched. Shrink
     Windows first (Disk Management) to make room.

   **File system** for SplashOS, its logs and the data partition:
   *bcachefs* (default) or *Btrfs*. One the live medium cannot create
   (no `mkfs.*`, no kernel support) is greyed out with the reason. The ESP
   stays FAT32 and the boot manager partition ext4 (its kernel mounts it
   without an initramfs).
4. **Confirm** (erasing asks once more) -> **progress** -> **restart**

Sizes are shown in binary units, like lsblk and the layout below, with the
decimal size printed on the box next to them: `477 GiB (512 GB)`.

The installation medium is never a target. It is found through dracut's
live mounts (`/run/initramfs/live`, `/run/rootfsbase`, followed through
partitions, device-mapper and loop devices) and through the
`root=live:CDLABEL=...` of the kernel command line, which still works with
`rd.live.ram`. The backend refuses it as well.

## Pieces

| File | Role |
|------|------|
| `src/gui.rs` | the GUI (`splash-installer`; `splash-installer --probe` prints what it sees) |
| `src/install.rs` | the backend `splashos-install` that does the work; usable alone from a root shell (`--help`) |
| `src/probe.rs`, `src/medium.rs`, `src/layout.rs`, `src/fs.rs` | disks, the installation medium, the partition layout, the file systems; shared by both |
| `src/sys.rs` | every outside call (tools, /proc, /sys) goes through `Sys`; `FakeSys` scripts it for tests |
| `data/splash-installer.service` | runs cage + the GUI on tty1 as root, only with `splashos.installer` on the kernel command line |
| `data/greetd-installer.conf` | `greetd.service.d/60-splash-installer.conf`: no login screen in installer mode |
| `data/splash-installer.pam` | the installer's logind session (cage needs a seat) |

The GUI runs `splashos-install` and reads its stdout:
`PROGRESS <percent> <message>`, `ERROR <message>`, `DONE`.

## What gets installed

```
ESP          512 MiB  vfat  EFI               \EFI\SplashOS\splashbm.efi (boot manager kernel)
boot manager   8 GiB  ext4  SplashBootloader  boot manager root + BLS entries + SplashOS kernel snapshot
SplashOS      20 GiB  <fs>  SplashOS          read-only image root (systemd.volatile=overlay)
logs           2 GiB  <fs>  splashos-logs     /var/log
data         rest     <fs>  splashos-data     /var and /home (>= 16 GiB)
```

The firmware boot entry `SplashOS` (efibootmgr, first in BootOrder) loads
the boot manager kernel through its EFI stub with
`root=PARTUUID=<boot manager> ro rootwait init=/sbin/init quiet ...`; the
boot manager kexecs SplashOS from `/loader/entries/splashos-*.conf`, whose
command line carries `root=UUID=<root> rootfstype=<fs>`.

The installer copies the two images from the live medium
(`LiveOS/squashfs.img`, `splashos/bootmanager.sqfs`), gives the new system
its own machine ID and points the boot entries at the new partitions.

## Building the ISO

`SplashBuilder/mkiso.sh` turns a finished build (`/mnt/splashos` +
`/mnt/bootmanager`) into the ISO. The `splash_installer` package must be in
the SplashOS root.

## Development

```sh
cargo build --release
# what the installer sees (disks, medium, file systems):
target/release/splash-installer --probe
# GUI against loop devices, without touching NVRAM:
sudo SPLASH_INSTALLER_SHOW_LOOP=1 SPLASH_INSTALLER_NO_NVRAM=1 \
     SPLASH_INSTALLER_ROOT_IMAGE=/path/squashfs.img \
     SPLASH_INSTALLER_BM_IMAGE=/path/bootmanager.sqfs \
     SPLASH_INSTALLER_BACKEND=$PWD/target/release/splashos-install \
     target/release/splash-installer
# backend alone:
sudo target/release/splashos-install --disk /dev/loop0 --mode wipe --filesystem btrfs \
     --yes --no-nvram --root-image /mnt/splashos --bootmanager-image /mnt/bootmanager
```

## Tests

`make test` (= `scripts/test.sh`) runs everything under `cargo llvm-cov`
and fails below 100% line, function and region coverage:

- **unit tests** (`src/**`): probe, layout, medium detection and every
  backend step and failure against a scripted system (`FakeSys`)
- **GUI** (`tests/gui.rs`, under `xvfb-run`): the real window clicked
  through erase / alongside / failure / dead-end flows with stand-in
  backends; the binary's `--probe` and its clean exit on SIGTERM
- **e2e** (`tests/e2e.rs`, root via sudo): the real backend on loop devices
  - erase with btrfs (directory and squashfs images), bcachefs when the host
  can, alongside an existing ESP + NTFS stand-in (left untouched), and the
  refusals: installation medium (mounted at `/run/initramfs/live`), mounted
  disk, too small

`make test-user` skips the root tests (and the gate). Needs
`cargo install cargo-llvm-cov`, `xvfb-run`, and for e2e btrfs-progs,
squashfs-tools, dosfstools.
