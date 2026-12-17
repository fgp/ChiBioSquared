#!/usr/bin/env bash
# Builds the base of the OS image: chibiosq-base-<N>.img.xz, everything of
# the image that does not depend on the chibiosq version. deploy/build-image.sh
# adds the package to it. Built rarely (when this script changes; then N is
# bumped), by hand; the result is published once and recorded in
# deploy/base-image.txt. docs/DEVELOPMENT.md, "OS image".
#
#   deploy/build-base.sh --from FILE [--out DIR] [--work DIR] [--no-zero]
#                        [--keep-work] [--docker]
#
# * --from: the Chi.Bio OS image of 2021-06-18 (BeagleBoard.org Debian 10 IoT
#   2020-08-25, kernel 4.19.94-ti-r61, one ext4 partition; an eMMC flasher),
#   .img or .img.xz, checked against the sha256 sums below.
# * Runs as root on Linux (loop devices, mount, chroot) with binfmt_misc for
#   armhf (qemu-user-static), or with --docker in a privileged
#   debian:bookworm container (CHIBIO_IMAGE_DOCKER_ARGS adds docker run
#   options, e.g. "--cpuset-cpus 2-7 --memory 8g"). Needs the network
#   (archive.debian.org).
# * What it does to the 2021 image, in order (each step logs what it did):
#   1. apt: archive.debian.org for buster (deb.debian.org no longer has it),
#      BeagleBoard's repository (repos.rcn-ee.com) commented out (it ships
#      kernels and board packages for newer kernels).
#   2. Kernel and boot: the kernel 4.19.94-ti-r61 of the 2021 image, built
#      by the Chi.Bio project with a shorter I2C timeout (docs/hal.md), stays
#      exactly as it is (its vmlinuz sha256 is checked, image-lib.sh).
#      apt-mark hold on every kernel/boot/firmware package (HOLD_RE), an apt
#      pin that forbids installing any kernel package (/etc/apt/
#      preferences.d/chibiosq-kernel), update-initramfs off during the
#      build; /boot and /lib/modules are compared before and after.
#   3. Removed: the legacy software (/root/chibio, the copy in /home/debian),
#      the web servers and IDE of the base (nginx, bonescript, Cloud9,
#      Node-RED, Node.js), Python 2 and 3 with the pip packages in
#      /usr/local, compilers and -dev packages, rsyslog, git, other unused
#      packages (PURGE_RE), then apt-get autoremove --purge.
#   4. apt-get full-upgrade to the last Debian 10 (buster, buster-updates,
#      buster/updates security), with the holds in place; sshfs installed.
#   5. Host name chibio (chibio.local over mDNS); the journal on flash with
#      a size cap (deploy/journald-chibio.conf; usermanual 8.3), as on the
#      lab's device (user's sign-off, 2026-12-18).
#   6. Clean-up for publishing (image-lib.sh): SSH host keys removed
#      (regenerated at first boot), /etc/machine-id emptied, logs, apt lists
#      and caches, shell histories, /tmp emptied. The default passwords of
#      the 2021 image are kept (debian/temppwd, root/root; user's decision).
#   7. Free space trimmed (--no-zero skips it), fsck, xz.
# * Network: as the 2021 image: connman runs DHCP on eth0, the USB gadget
#   network (192.168.7.2 / 192.168.6.2) comes from bb-usb-gadgets;
#   /etc/network/interfaces only has lo.
# * Output: <out>/chibiosq-base-<N>.img.xz, .sha256 and .manifest.txt (held,
#   purged, autoremoved, upgraded and installed packages, used MB).
set -euo pipefail
umask 022
. "$(dirname "$(realpath "$0")")/image-lib.sh"

# The version of the base: bump it with every change of this script that
# changes the result, and record the new base in deploy/base-image.txt.
BASE_VERSION=1
# The 2021 Chi.Bio OS image.
FROM_NAME=ChiBio-OS-2021-06-18.img
FROM_SHA256_XZ=ed83bb07063516d8e08e9f19bda9d019f2c0c8dd383bd95bcff59794a1260094
FROM_SHA256_IMG=3b6cd3ca5b4365c3023e634aac56121be83286cfca3ec435bf74635cd631084e

# Kept at the 2021 image's versions (apt-mark hold): the kernel image and
# module packages, the board's overlays, customizations, USB gadget set-up
# and firmware, u-boot tools, initramfs-tools.
HOLD_RE='^(linux-image-.*|linux-headers-.*|linux-base|.*-modules-4\.19\..*|bbb\.io-kernel-.*|bb-cape-overlays|bb-customizations|bb-usb-gadgets|bb-wl18xx-firmware|bb-bbai-firmware|u-boot.*|initramfs-tools.*|firmware-.*|ti-cmem.*|ipumm-.*|vpdma-.*|device-tree-compiler)$'
# Purged: web servers, IDE and Node.js; Python; compilers and development
# packages; rsyslog (the journal is the log); other unused packages.
PURGE_RE='^(nginx|nginx-.*|libnginx-mod-.*|bonescript|bone101|c9-core-installer|bb-node-red-installer|doc-beaglebone-getting-started|mjpg-streamer|nodejs|nodejs-doc|npm|libnode.*|node-.*|gyp|python|python2.*|python3|python3\..*|python-.*|python3-.*|libpython.*|dh-python|build-essential|gcc|gcc-8|g\+\+|g\+\+-8|cpp|cpp-8|binutils.*|libbinutils|libc6-dev|libc-dev-bin|libstdc\+\+-8-dev|libgcc-8-dev|linux-libc-dev|manpages-dev|autoconf|automake|autotools-dev|libtool|pkg-config|make|dpkg-dev|.*-dev|pru-software-support-package|ti-pru-cgt-installer|librobotcontrol|rsyslog|git|git-man|pastebinit|cloud-guest-utils|lsb-release)$'
# Installed in addition.
INSTALL=(sshfs)
# Must still be installed at the end (boot, network, access).
REQUIRED=(systemd udev connman bb-usb-gadgets bb-customizations bb-cape-overlays dnsmasq
    wpasupplicant openssh-server avahi-daemon sudo apt i2c-tools curl wget less nano sshfs)
HOSTNAME_=chibio

from="" out="" work="" zero=1 docker=0
while [ $# -gt 0 ]; do
    case "$1" in
        --from) from="$2"; shift ;;
        --out) out="$2"; shift ;;
        --work) work="$2"; shift ;;
        --no-zero) zero=0 ;;
        --keep-work) keep=1 ;;
        --docker) docker=1 ;;
        *) die "usage: $0 --from FILE [--out DIR] [--work DIR] [--no-zero] [--keep-work] [--docker]" ;;
    esac
    shift
done
[ -n "$from" ] && [ -f "$from" ] || die "--from FILE: $FROM_NAME(.xz)"
from="$(realpath "$from")"
out="$(realpath -m "${out:-dist}")"
work="$(realpath -m "${work:-$out/work}")"
name="chibiosq-base-$BASE_VERSION"

if [ "$docker" = 1 ]; then
    mkdir -p "$out" "$work"
    DOCKER_VOLS=(-v "$from:$from:ro" -v "$out:$out" -v "$work:$work")
    args=(--from "$from" --out "$out" --work "$work")
    [ "$zero" = 1 ] || args+=(--no-zero)
    [ "$keep" = 0 ] || args+=(--keep-work)
    run_in_docker "${args[@]}"
fi
need_root
mkdir -p "$out" "$work"

log "checking $from"
sum="$(sha256_of "$from")"
case "$from" in
    *.xz) [ "$sum" = "$FROM_SHA256_XZ" ] || die "$from: sha256 $sum, expected $FROM_SHA256_XZ" ;;
    *) [ "$sum" = "$FROM_SHA256_IMG" ] || die "$from: sha256 $sum, expected $FROM_SHA256_IMG" ;;
esac
open_image "$from" "$work/$name.img" "$work"
used_before="$(df_used)"

# --- 1. apt sources -----------------------------------------------------------
log "apt: archive.debian.org; repos.rcn-ee.com off"
sed -i -e 's|http://deb.debian.org/debian-security|http://archive.debian.org/debian-security|' \
       -e 's|http://deb.debian.org/debian|http://archive.debian.org/debian|' \
       -e 's|^deb \(.*repos\.rcn-ee\.com.*\)$|# chibiosq OS image: off (it ships kernels and board packages for newer kernels; the kernel is held)\n#deb \1|' \
       "$R/etc/apt/sources.list"
grep -q '^deb http://archive.debian.org/debian buster ' "$R/etc/apt/sources.list" || die "sources.list: no buster archive line"
! grep -rqs '^deb .*rcn-ee' "$R/etc/apt/sources.list" "$R/etc/apt/sources.list.d" || die "repos.rcn-ee.com still on"
ch apt-get update -q >&2

# --- 2. kernel and boot: hold, pin ----------------------------------------------
mapfile -t hold < <(pkgs | grep -E "$HOLD_RE" || true)
log "holding ${#hold[@]} packages: ${hold[*]}"
ch apt-mark hold "${hold[@]}" >/dev/null
cat >"$R/etc/apt/preferences.d/chibiosq-kernel" <<'EOF'
# chibiosq OS image: the device runs the kernel 4.19.94-ti-r61 of the 2021
# Chi.Bio OS image, built by the Chi.Bio project with a shorter I2C timeout;
# no package provides that build. No kernel package may be installed, not
# even linux-image-4.19.94-ti-r61 (BeagleBoard's build of the same name would
# replace it); apt-mark showhold lists the held kernel and board packages
# too. docs/usermanual.md, 8.5.
Package: /^linux-image-/ /^linux-headers-/ /^bbb\.io-kernel-/ /^linux-image-armmp/
Pin: version *
Pin-Priority: -1
EOF

# --- 3. removal ---------------------------------------------------------------
log "removing the legacy software"
rm -rf "$R/root/chibio"
for f in app.py static templates cb.sh setup.sh README.md bin Adafruit_BBIO-1.2.0 Adafruit_BBIO-1.2.0.tar.gz .c9; do
    rm -rf "${R:?}/home/debian/$f"
done
mapfile -t purge < <(pkgs | grep -E "$PURGE_RE" || true)
log "purging ${#purge[@]} packages: ${purge[*]}"
# The 2021 image holds some of them (c9-core-installer, with a pin).
mapfile -t base_held < <(ch apt-mark showhold | grep -E "$PURGE_RE" || true)
[ ${#base_held[@]} = 0 ] || ch apt-mark unhold "${base_held[@]}" >/dev/null
rm -f "$R/etc/apt/preferences.d/c9-core-installer"
apt_get purge "${purge[@]}" >&2
# What the packages left behind, and what was never packaged: the IDE's
# and Node-RED's files, global npm and pip packages (Python is gone), the
# sources of the board's libraries, logs of removed services.
rm -rf "$R/opt/cloud9" "$R/opt/cloud9_support" "$R/opt/node-red" "$R/var/lib/cloud9" "$R/opt/source" \
       "$R/usr/local/lib/node_modules" "$R/usr/local/lib/python2.7" "$R/usr/local/lib/python3.7" \
       "$R/var/cache/doc-beaglebone-getting-started" "$R/var/log/robotcontrol" "$R/var/log/nginx" \
       "$R/etc/nginx" "$R/var/www" \
       "$R/root/.c9" "$R/root/.cache" "$R/root/.local" "$R/root/.npm" "$R/home/debian/.npm"
for d in /usr/lib/python3 /usr/lib/python2.7; do
    ch dpkg -S "$d" >/dev/null 2>&1 || rm -rf "${R:?}$d"
done
# Enable links the purged packages left (the 2021 image enabled them by hand).
ch find /etc/systemd/system -xtype l -print -delete >&2
find "$R/usr/local/bin" -mindepth 1 -maxdepth 1 \( -name '__pycache__' -o -name '*.pyc' \) -exec rm -rf {} +
for f in "$R"/usr/local/bin/*; do
    [ -f "$f" ] && head -c 128 "$f" | grep -q '^#!.*python' && rm -f "$f"
done

# --- 4. upgrade ---------------------------------------------------------------
log "full-upgrade (buster)"
ch apt-get -s full-upgrade | grep -E '^(Inst|Remv) ' >"$work/upgrade.txt" || true
apt_get full-upgrade >&2
apt_get install --no-install-recommends "${INSTALL[@]}" >&2
ch apt-get -s autoremove --purge | sed -n 's/^Purg \([^ ]*\).*/\1/p' >"$work/autoremove.txt"
log "autoremove: $(tr '\n' ' ' <"$work/autoremove.txt")"
apt_get autoremove --purge >&2

# --- 5. host name, journal -------------------------------------------------------
log "host name $HOSTNAME_"
echo "$HOSTNAME_" >"$R/etc/hostname"
sed -i "s/^127\.0\.1\.1\s.*/127.0.1.1\t$HOSTNAME_.localdomain\t$HOSTNAME_/" "$R/etc/hosts"
grep -q "^127\.0\.1\.1.*\b$HOSTNAME_\$" "$R/etc/hosts" || die "/etc/hosts: no 127.0.1.1 line"
log "journal on flash, capped"
install -D -m 0644 "$(dirname "$(realpath "$0")")/journald-chibio.conf" "$R/etc/systemd/journald.conf.d/chibio.conf"
ch install -d -m 2755 -g systemd-journal /var/log/journal

# --- checks -------------------------------------------------------------------------
log "checks"
check_kernel_unchanged "$work"
held="$(ch apt-mark showhold)"
for p in "${hold[@]}"; do grep -qx "$p" <<<"$held" || die "$p no longer held"; done
missing=()
for p in "${REQUIRED[@]}" "${hold[@]}"; do pkgs | grep -qx "$p" || missing+=("$p"); done
[ ${#missing[@]} = 0 ] || die "not installed: ${missing[*]}"
left="$(pkgs | grep -E "$PURGE_RE" || true)"
[ -z "$left" ] || die "still installed: $left"
for p in linux-image-armmp "linux-image-$KERNEL"; do
    ch apt-get -s install "$p" >/dev/null 2>&1 && die "the kernel pin does not block $p"
done
for u in avahi-daemon.service connman.service ssh.service generic-board-startup.service systemd-timesyncd.service; do
    [ "$(ch systemctl is-enabled "$u" 2>/dev/null)" = enabled ] || die "$u not enabled"
done
for u in nginx.service bonescript.socket cloud9.socket nodered.socket rsyslog.service chibio-legacy.service; do
    [ -e "$R/lib/systemd/system/$u" ] || [ -e "$R/etc/systemd/system/$u" ] && die "$u still there"
done
[ ! -e "$R/root/chibio" ] && [ ! -e "$R/home/debian/app.py" ] || die "legacy software still there"
ch dpkg --audit >&2 || die "dpkg --audit"

clean_for_publishing "$work"
used_after="$(df_used)"
log "used: ${used_before} MB before, ${used_after} MB after"
{
    echo "base: $name.img.xz"
    echo "from: $FROM_NAME (sha256 of .img: $FROM_SHA256_IMG)"
    echo "kernel: $KERNEL (vmlinuz sha256 $KERNEL_SHA256; held: ${hold[*]})"
    echo "purged: ${purge[*]}"
    echo "autoremoved: $(tr '\n' ' ' <"$work/autoremove.txt")"
    echo "upgraded:"
    sed -n 's/^Inst \([^ ]*\) \[\([^]]*\)\] (\([^ ]*\) .*/  \1 \2 -> \3/p' "$work/upgrade.txt"
    echo "installed:"
    sed -n 's/^Inst \([^ ]*\) (\([^ ]*\) .*/  \1 \2/p' "$work/upgrade.txt"
    echo "used: ${used_before} MB -> ${used_after} MB"
} >"$out/$name.manifest.txt"
path="$(close_image "$out" "$name" "$zero")"
chown_outputs "$out" "$work"
echo "$path"
