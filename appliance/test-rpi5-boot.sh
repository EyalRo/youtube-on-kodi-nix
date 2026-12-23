#!/usr/bin/env bash
# Boots the Pi 5 card image in QEMU: its own kernel, initrd and root file system, on QEMU's generic
# ARM board (QEMU has no Pi 5). Covers the kernel, the services, the UI on a virtual display and a
# film played from the UI on the CPU. The Pi's firmware stage, device tree, HDMI (picture and
# sound), GPU and HEVC decoder are not covered.
#
#   test-rpi5-boot.sh nixos-image-rpi5-kernel.img[.zst] [output directory]
#
# Needs qemu-system-aarch64, ffmpeg, imagemagick, socat, mtools, zstd, jq, util-linux, ssh and root (to mount a copy of the image).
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
  -global virtio-mmio.force-legacy=false -device virtio-gpu-device,xres=1920,yres=1080 \
  -device qemu-xhci -device usb-kbd \
  -monitor "unix:$work/monitor,server,nowait" -display none -serial "file:$out/console.log" &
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

# There is no NAS here: stand in for the library with one film, and the library daemon must list it.
ffmpeg -v error -f lavfi -i testsrc2=s=640x360:r=24:d=600 -f lavfi -i sine=d=600 \
  -c:v libx265 -preset ultrafast -pix_fmt yuv420p10le -x265-params log-level=error -c:a ac3 "$work/film.mkv"
vm 'set -e; systemctl stop media-retry.timer; for d in movies tv roms youtube; do mkdir -p /media/$d; mount -t tmpfs tmpfs /media/$d; done; mkdir "/media/movies/Test Film (2020)"; cat > "/media/movies/Test Film (2020)/Test Film (2020).mkv"' < "$work/film.mkv"
vm 'systemctl reset-failed mediad; systemctl start mediad; ls -l /dev/dri'
retry() { local n; for ((n = 0; n < $1; n++)); do vm "$2" && return; sleep 5; done; echo "gave up on: $2"; return 1; }
retry 12 'curl -fsS http://127.0.0.1:8730/health | grep -q "\"entries\":1"'

key() { echo "sendkey $1" | socat - "unix-connect:$work/monitor" > /dev/null; sleep 3; }
# A screenshot, which must not be a blank screen.
shot() {
  echo "screendump $work/$1.ppm" | socat - "unix-connect:$work/monitor" > /dev/null
  sleep 3
  convert "$work/$1.ppm" "$out/$1.png"
  local colours
  colours=$(identify -format %k "$out/$1.png")
  echo "--- $1: $colours colours"
  [ "$colours" -gt 100 ]
}
# The compositor runs in a login session, outside its unit's own log.
ui='journalctl -b --no-pager -o cat -t cage'
check_ui() {
  # The UI started before the library was there; start it again as a boot with the NAS up would.
  vm 'systemctl restart cage-tty1' && retry 36 "$ui | grep -q 'rows loaded'" && sleep 20 && shot ui || return 1
  key ret
  shot detail || return 1
  vm 'pgrep -x play' > /dev/null || key ret
  retry 24 'pgrep -x play > /dev/null' && sleep 40 && shot film && vm 'pgrep -x play' > /dev/null
}
passed=1
check_ui || passed=
diag() { vm 'top -b -n1 -H | head -25; P=$(pgrep -x play); for t in /proc/$P/task/*; do echo "$(cat $t/comm) $(cat $t/wchan) $(cut -d" " -f3 $t/stat)"; done; date; journalctl -b -o cat -t cage --no-pager | grep -v "vo/gpu" | tail -n 12 | cut -c1-300; curl -s http://127.0.0.1:8730/rows/library | head -c 600'; }
diag; sleep 60; diag; shot film-later || true
echo "=== null audio, no UI spinner change"
vm 'mkdir -p /run/systemd/system/cage-tty1.service.d; printf "[Service]\nEnvironment=PLAYER_AUDIO_DEVICE=auto\nEnvironment=\"PLAYER_MPV_ARGS=--hwdec=drm --profile=fast --ao=null\"\n" > /run/systemd/system/cage-tty1.service.d/t.conf; systemctl daemon-reload; systemctl restart cage-tty1'
sleep 45; key ret; sleep 60; diag; shot film-null || true; sleep 30; shot film-null2 || true; diag
vm "$ui" > "$out/ui.txt"
vm 'journalctl -b --no-pager' > "$out/journal.txt"
vm poweroff || true
timeout 120 tail --pid=$qemu -f /dev/null || true
[ -n "$passed" ] || { echo "--- the UI check failed"; exit 1; }
echo "--- boot test passed"
