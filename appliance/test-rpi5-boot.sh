#!/usr/bin/env bash
# Boots the Pi 5 card image in QEMU: its own kernel, initrd and root file system, on QEMU's generic
# ARM board (QEMU has no Pi 5). Covers the kernel up to the running services. The Pi's firmware
# stage, device tree, HDMI, GPU and HEVC decoder are not covered.
#
#   test-rpi5-boot.sh nixos-image-rpi5-kernel.img[.zst] [output directory]
#
# Needs qemu-system-aarch64, mtools, zstd, jq, util-linux, ssh and root (to mount a copy of the image).
set -euo pipefail
image=$1
out=${2:-boot-test}
mkdir -p "$out"
work=$(mktemp -d)
qemu=
cleanup() {
  [ -z "$qemu" ] || kill "$qemu" 2>/dev/null || true
  if mountpoint -q "$work/root"; then umount "$work/root"; fi
  rm -rf "$work"
}
trap cleanup EXIT

case $image in
  *.zst) zstd -dq "$image" -o "$work/disk.img" ;;
  *) cp "$image" "$work/disk.img" ;;
esac
chmod u+w "$work/disk.img"
# As on a larger card: the first boot grows the root partition.
truncate -s +4G "$work/disk.img"

part() { sfdisk --json "$work/disk.img" | jq ".partitiontable.partitions[$1].start * 512"; }
fat="$work/disk.img@@$(part 0)"
echo "--- firmware partition"
mdir -/ -b -i "$fat" :: | tee "$out/firmware-files.txt" | grep -v overlays || true
for f in config.txt; do mtype -i "$fat" "::$f" | tee "$out/$f"; done
gen=::nixos/default
[ -n "$(mdir -b -i "$fat" $gen 2>/dev/null)" ] || gen=$(mdir -/ -b -i "$fat" :: | grep '/kernel.img$' | head -n1 | sed 's,/kernel.img$,,')
mcopy -i "$fat" "$gen/kernel.img" "$gen/initrd" "$gen/cmdline.txt" "$work/"
# What the Pi 5's boot loader needs beside them.
grep -q 'bcm2712-rpi-5-b.dtb' "$out/firmware-files.txt"
grep -q 'vc4-kms-v3d-pi5.dtbo' "$out/firmware-files.txt"

# A throwaway key, in this copy of the image only, so the test can log in.
ssh-keygen -q -t ed25519 -N "" -f "$work/key"
mkdir "$work/root"
mount -o "loop,offset=$(part 1)" "$work/disk.img" "$work/root"
install -d -m700 "$work/root/root" "$work/root/root/.ssh"
install -m600 "$work/key.pub" "$work/root/root/.ssh/authorized_keys"
umount "$work/root"

qemu-system-aarch64 -M virt,gic-version=3 -cpu cortex-a76 -smp 4 -m 4096 \
  -kernel "$work/kernel.img" -initrd "$work/initrd" \
  -append "$(cat "$work/cmdline.txt") console=ttyAMA0" \
  -drive "file=$work/disk.img,format=raw,if=none,id=sd,cache=unsafe" -device virtio-blk-device,drive=sd \
  -netdev user,id=n,hostfwd=tcp:127.0.0.1:2222-:22 -device virtio-net-device,netdev=n \
  ${QEMU_EXTRA:-} -display none -serial "file:$out/console.log" &
qemu=$!

vm() { ssh -q -i "$work/key" -p 2222 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=20 root@127.0.0.1 "$@"; }
for ((n = 0; n < 60; n++)); do
  vm true && break
  kill -0 $qemu || { echo "QEMU stopped"; tail -n 100 "$out/console.log"; exit 1; }
  sleep 10
done
vm true || { echo "no ssh after 10 minutes"; tail -n 150 "$out/console.log"; exit 1; }
echo "--- ssh is up after ${SECONDS}s"

vm 'uname -a; getconf PAGESIZE; systemctl is-system-running --wait; systemctl --failed --no-legend --plain; df -h /; lsblk; nproc' 2>&1 | tee "$out/system.txt" || true
vm 'journalctl -b --no-pager' > "$out/journal.txt"

# There is no NAS here: stand in for the library with empty directories, and the library daemon must start.
vm 'set -e; systemctl stop media-retry.timer; for d in movies tv roms youtube; do mountpoint -q /media/$d || { mkdir -p /media/$d; mount -t tmpfs tmpfs /media/$d; }; done; systemctl reset-failed mediad || true; systemctl start mediad; sleep 5; systemctl is-active mediad; curl -fsS http://127.0.0.1:8730/health' | tee "$out/mediad.txt"
eval "${VM_PROBE:-true}"
vm 'journalctl -b --no-pager' > "$out/journal.txt"
vm poweroff || true
timeout 120 tail --pid=$qemu -f /dev/null || true
echo "--- boot test passed"
