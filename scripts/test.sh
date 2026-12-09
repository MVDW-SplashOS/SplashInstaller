#!/bin/sh
# All installer tests with a coverage gate (100% lines, functions, regions):
#   unit tests   scripted system (FakeSys), no root, no disks
#   tests/gui.rs the real GUI under Xvfb, clicked through every page
#   tests/e2e.rs the real backend as root on loop devices (sudo)
#
#   scripts/test.sh            everything, with the gate
#   scripts/test.sh --no-e2e   without root (the gate is then skipped:
#                              the e2e tests cover the binaries' main())
#
# Needs: cargo-llvm-cov (cargo install cargo-llvm-cov; rustup component
# add llvm-tools), xvfb-run, and for e2e: sudo, btrfs-progs, squashfs-tools,
# dosfstools, e2fsprogs, util-linux. bcachefs is tested when the host has
# mkfs.bcachefs and the module.
set -eu
cd "$(dirname "$0")/.."

e2e=1
[ "${1:-}" = "--no-e2e" ] && e2e=0
if [ "$e2e" = 1 ]; then
    sudo -v
    export SPLASH_INSTALLER_E2E=1
fi

cargo llvm-cov clean --workspace
env -u WAYLAND_DISPLAY GDK_BACKEND=x11 xvfb-run -a cargo llvm-cov --no-report --all-targets -- --test-threads=1
if [ "$e2e" = 1 ]; then
    cargo llvm-cov report --show-missing-lines \
        --fail-under-lines 100 --fail-under-functions 100 --fail-under-regions 100
else
    cargo llvm-cov report --show-missing-lines
fi
