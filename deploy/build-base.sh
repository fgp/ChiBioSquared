#!/usr/bin/env bash
# Builds the base of the Chi.Bio OS image: chibiosq-base-<N>.img.xz, everything
# of the image that does not depend on the chibiosq version. It is made from
# the Chi.Bio OS image of 2021-06-18 by this script alone (self-contained; the
# tag base-<N> of https://github.com/fgp/ChiBioSquared holds the script that
# made base <N>, and the release base-<N> the result). deploy/build-image.sh
# adds the chibiosq package to it. docs/DEVELOPMENT.md, "OS image".
#
#   build-base.sh [--from FILE] [--out DIR] [--work DIR] [--no-zero]
#                 [--keep-work] [--docker]
#
# * The original: ChiBio-OS-2021-06-18.img.xz (sha256 below), the Chi.Bio OS
#   image of 2021-06-18 by the Chi.Bio project (BeagleBoard.org Debian 10 IoT
#   image 2020-08-25 with the legacy Chi.Bio software; one ext4 partition; an
#   eMMC flasher), from
#   https://www.dropbox.com/s/ehj2sqh6v4omoht/ChiBio-OS-2021-06-18.img.xz?dl=0
#   --from FILE uses a local copy (.img or .img.xz); without it the script
#   downloads it from there into the work directory. Checked against the
#   sha256 sums below either way.
# * The kernel, kept exactly as in the original: 4.19.94-ti-r61, built by the
#   Chi.Bio project in 2021 from BeagleBoard's tree, tag 4.19.94-ti-r61,
#   https://github.com/beagleboard/linux/tree/4.19.94-ti-r61
#   (per the Chi.Bio forum with the I2C driver's timeout shortened to about
#   50 ms; docs/kernel.md). Its vmlinuz sha256 is checked (KERNEL_SHA256).
# * Runs as root on Linux (loop devices, mount, chroot) with binfmt_misc for
#   armhf (qemu-user-static), or with --docker in a privileged
#   debian:bookworm container (CHIBIO_IMAGE_DOCKER_ARGS adds docker run
#   options, e.g. "--cpuset-cpus 2-7 --memory 8g"). Needs the network
#   (archive.debian.org).
# * What it does to the original, in order (each step logs what it did):
#   1. apt: archive.debian.org for buster (deb.debian.org no longer has it),
#      BeagleBoard's repository (repos.rcn-ee.com) commented out (it ships
#      kernels and board packages for newer kernels).
#   2. Kernel and boot stay as they are: apt-mark hold on the kernel and
#      board packages (HOLD_RE), an apt pin that forbids installing any
#      kernel package (/etc/apt/preferences.d/chibiosq-kernel),
#      update-initramfs off during the build; /boot and /lib/modules are
#      compared before and after (only the old kernel's initrd is removed).
#   3. Removed: the legacy software (/root/chibio, the copy in /home/debian),
#      the web servers and IDE (nginx, bonescript, Cloud9, Node-RED,
#      Node.js), Python 2 and 3 with the pip packages in /usr/local,
#      compilers and -dev packages, rsyslog, git, Wi-Fi and Bluetooth
#      (firmware, tools, wpasupplicant, unowned firmware in /lib/firmware),
#      the BeagleBone AI's firmware, unused libraries and tools (PURGE_RE);
#      files no package owns: /opt/scripts/.git, a cape's test video, the old
#      kernel's initrd; then apt-get autoremove --purge.
#   4. apt-get full-upgrade to the last Debian 10 (buster, buster-updates,
#      buster/updates security), with the holds in place; sshfs installed.
#   5. Host name chibio (chibio.local over mDNS); the journal on flash with
#      a size cap (/etc/systemd/journald.conf.d/chibio.conf; usermanual 8.3).
#   6. Checks; clean-up for publishing: SSH host keys removed (regenerated at
#      first boot), /etc/machine-id emptied, logs, apt lists and caches,
#      shell histories, /tmp emptied. The default passwords of the original
#      are kept (debian/temppwd, root/root).
#   7. Free space trimmed (--no-zero skips it), fsck, xz -9e.
# * Network: as in the original: connman runs DHCP on eth0, the USB gadget
#   network (192.168.7.2 / 192.168.6.2) comes from bb-usb-gadgets;
#   /etc/network/interfaces only has lo (enforced).
# * Output: <out>/chibiosq-base-<N>.img.xz, .sha256 and .manifest.txt (held,
#   purged, autoremoved, upgraded and installed packages, used MB).
set -euo pipefail
umask 022

KERNEL=4.19.94-ti-r61
# sha256 of /boot/vmlinuz-$KERNEL in the 2021 Chi.Bio OS image and on the
# lab's device: a Chi.Bio rebuild of BeagleBoard's kernel with a shorter I2C
# timeout; BeagleBoard's package of the same name is a different file.
KERNEL_SHA256=0ccc299f6fa2b9da34163653828f651f53c097c9f3ee190432b7a762a6c667b8

die() { echo "$(basename "$0" .sh): $*" >&2; exit 1; }
log() { echo "== $*" >&2; }

# Re-runs this script in a privileged debian:bookworm container with the
# volumes in DOCKER_VOLS; the outputs belong to the caller
# (CHIBIO_IMAGE_OWNER). Paths must be absolute.
run_in_docker() {
    # shellcheck disable=SC2086  # extra docker options, word-split on purpose
    exec docker run --rm --privileged ${CHIBIO_IMAGE_DOCKER_ARGS:-} -v "$(realpath "$0"):/build-base.sh:ro" \
        "${DOCKER_VOLS[@]}" -e CHIBIO_IMAGE_OWNER="$(id -u):$(id -g)" debian:bookworm bash -c '
        set -e
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            xz-utils fdisk e2fsprogs util-linux mount curl ca-certificates qemu-user-static >/dev/null
        exec bash /build-base.sh "$@"' build-base "$@"
}

need_root() {
    [ "$(id -u)" = 0 ] || die "needs root (loop devices, mount, chroot); or use --docker"
    local t
    for t in losetup mount chroot sfdisk e2fsck xz sha256sum fstrim; do
        command -v "$t" >/dev/null || die "missing tool: $t"
    done
    [ -e /proc/sys/fs/binfmt_misc/status ] || mount -t binfmt_misc binfmt_misc /proc/sys/fs/binfmt_misc 2>/dev/null || true
    grep -qs '^enabled' /proc/sys/fs/binfmt_misc/qemu-arm || die "no binfmt_misc handler for armhf (qemu-user-static, docker/setup-qemu-action)"
}

# sha256_of FILE
sha256_of() { sha256sum "$1" | cut -d' ' -f1; }

img="" R="" loop="" keep=0 qemu_copied=0 initramfs_conf=""
close_mounts() {
    local m
    for m in var/cache/apt/archives tmp run dev/pts dev sys proc; do
        mountpoint -q "$R/$m" && umount -l "$R/$m"
    done
}
cleanup() {
    set +e
    if [ -n "$loop" ]; then
        close_mounts
        mountpoint -q "$R" && umount "$R"
        losetup -d "$loop"
    fi
    [ "$keep" = 1 ] || [ -z "$img" ] || rm -f "$img"
}
trap cleanup EXIT

ch() { chroot "$R" env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin LANG=C.UTF-8 DEBIAN_FRONTEND=noninteractive "$@"; }
apt_get() { ch apt-get -y -q -o Dpkg::Options::=--force-confold -o Dpkg::Options::=--force-confdef "$@"; }
pkgs() { ch dpkg-query -W -f '${db:Status-Abbrev} ${Package}\n' | awk '$1 ~ /^.i/ {print $2}'; }
df_used() { df -m --output=used "$R" | tail -1 | tr -d ' '; }
boot_manifest() {
    (cd "$R" && find boot lib/modules -xdev -type f -print0 | sort -z | xargs -0 sha256sum \
        && find boot lib/modules -xdev -type l -printf '%p -> %l\n' | sort)
}

# open_image SOURCE(.img|.img.xz) IMG WORK: copies SOURCE to IMG, mounts its
# first (only) partition at WORK/mnt (R) and prepares it as an armhf chroot
# (proc, sys, dev, tmpfs /run and /tmp, WORK/apt-cache as apt's archives,
# name resolution, no service starts, update-initramfs off). Checks the
# kernel.
open_image() {
    local src="$1" work="$3" start t
    img="$2"
    log "copying $(basename "$src") to $img"
    rm -f "$img"
    case "$src" in
        *.xz) xz -dc -T0 "$src" | dd of="$img" bs=4M iflag=fullblock conv=sparse status=none ;;
        *) cp --sparse=always "$src" "$img" ;;
    esac
    start="$(sfdisk -d "$img" | sed -n 's/^.*img1 : start= *\([0-9]*\),.*/\1/p')"
    [ -n "$start" ] || die "no partition 1 in $img"
    loop="$(losetup -f --show -o $((start * 512)) "$img")"
    R="$work/mnt"
    mkdir -p "$R" "$work/apt-cache/partial"
    mount "$loop" "$R"
    mount -t proc proc "$R/proc"
    mount --rbind /sys "$R/sys"
    mount --bind /dev "$R/dev"
    mount --bind /dev/pts "$R/dev/pts"
    mount -t tmpfs tmpfs "$R/run"
    mount -t tmpfs tmpfs "$R/tmp"
    mount --bind "$work/apt-cache" "$R/var/cache/apt/archives"
    # Name resolution: /etc/resolv.conf is a link into /run (connman).
    if [ -L "$R/etc/resolv.conf" ]; then
        t="$(readlink "$R/etc/resolv.conf")"
        case "$t" in /run/*) mkdir -p "$R$(dirname "$t")"; cat /etc/resolv.conf >"$R$t" ;; *) die "unexpected /etc/resolv.conf -> $t" ;; esac
    else
        die "expected /etc/resolv.conf to be a link (connman)"
    fi
    if ! grep -qs '^flags:.*F' /proc/sys/fs/binfmt_misc/qemu-arm; then
        command -v qemu-arm-static >/dev/null || die "binfmt for armhf without the F flag, and no qemu-arm-static to copy"
        cp "$(command -v qemu-arm-static)" "$R/usr/bin/qemu-arm-static"
        qemu_copied=1
    fi
    [ "$(ch uname -m)" = armv7l ] || die "the chroot does not run armhf binaries"
    printf '#!/bin/sh\n# chibiosq image build: no service starts in the chroot\nexit 101\n' >"$R/usr/sbin/policy-rc.d"
    chmod 0755 "$R/usr/sbin/policy-rc.d"
    initramfs_conf="$R/etc/initramfs-tools/update-initramfs.conf"
    cp -p "$initramfs_conf" "$work/update-initramfs.conf.orig"
    sed -i 's/^update_initramfs=.*/update_initramfs=no/' "$initramfs_conf"

    grep -q "^uname_r=$KERNEL\$" "$R/boot/uEnv.txt" || die "uEnv.txt does not boot $KERNEL"
    [ "$(ls "$R/lib/modules")" = "$KERNEL" ] || die "other kernels' modules: $(ls "$R/lib/modules")"
    [ "$(sha256_of "$R/boot/vmlinuz-$KERNEL")" = "$KERNEL_SHA256" ] || die "vmlinuz-$KERNEL is not the Chi.Bio build"
    boot_manifest >"$work/boot-before.sha256"
}

# check_kernel_unchanged WORK: /boot and /lib/modules as when opened.
check_kernel_unchanged() {
    boot_manifest >"$1/boot-after.sha256"
    if ! cmp -s "$1/boot-before.sha256" "$1/boot-after.sha256"; then
        diff "$1/boot-before.sha256" "$1/boot-after.sha256" >&2 || true
        die "/boot or /lib/modules changed"
    fi
    grep -q "^uname_r=$KERNEL\$" "$R/boot/uEnv.txt" || die "uEnv.txt changed"
}

# clean_for_publishing WORK: undoes the chroot preparation and removes what
# must not be published or is generated at first boot.
clean_for_publishing() {
    log "clean-up"
    cp -p "$1/update-initramfs.conf.orig" "$initramfs_conf"
    rm -f "$R/usr/sbin/policy-rc.d"
    [ "$qemu_copied" = 0 ] || rm -f "$R/usr/bin/qemu-arm-static"
    ch apt-get clean
    rm -rf "$R"/var/lib/apt/lists/* "$R"/var/cache/apt/*.bin "$R"/var/cache/debconf/*-old "$R"/var/lib/dpkg/*-old
    # SSH host keys: regenerated at first boot (generic-board-startup; the
    # eMMC flasher sets the flag too).
    rm -f "$R"/etc/ssh/ssh_host_*
    touch "$R/etc/ssh/ssh.regenerate"
    # machine-id: empty, generated at first boot; D-Bus falls back to it.
    : >"$R/etc/machine-id"
    rm -f "$R/var/lib/dbus/machine-id" "$R/var/lib/systemd/random-seed"
    # Logs (the journal too), histories, temporary files.
    find "$R/var/log" -type f \( -name '*.gz' -o -name '*.[0-9]' -o -name '*.old' -o -name '*.journal' -o -name '*.journal~' \) -delete
    find "$R/var/log" -type f -exec truncate -s 0 {} +
    rm -f "$R"/root/.bash_history "$R"/home/*/.bash_history "$R"/root/.viminfo "$R"/home/*/.viminfo \
          "$R"/root/.lesshst "$R"/home/*/.lesshst "$R"/root/.wget-hsts "$R"/home/*/.wget-hsts
    rm -rf "$R"/root/.gnupg "$R"/home/*/.gnupg "$R"/home/debian/.gitconfig "${R:?}"/var/tmp/* "$R"/var/backups/*
    # The clock starts no earlier than the build (fake-hwclock).
    date -u '+%Y-%m-%d %H:%M:%S' >"$R/etc/fake-hwclock.data"
}

# close_image OUT NAME ZERO: unmounts, trims the free space (ZERO=1), checks
# the file system, writes OUT/NAME.img.xz and its .sha256 (its path in
# image_xz). Not in a subshell: it clears loop for the exit handler.
close_image() {
    local out="$1" name="$2" zero="$3"
    close_mounts
    if [ "$zero" = 1 ]; then
        log "trimming free space"
        # Commit the journal first: ext4 trims blocks freed in a transaction
        # that is not committed yet only later, so without it the files just
        # deleted (apt lists, caches) would stay in the image as free but
        # non-zero blocks (55 MB in a base built without it).
        sync -f "$R"
        fstrim -v "$R" >&2
    fi
    umount "$R"
    e2fsck -fy "$loop" >&2 || [ $? -le 1 ] || die "e2fsck"
    losetup -d "$loop"
    loop=""
    log "compressing"
    xz -T0 -9e -c "$img" >"$out/$name.img.xz.part"
    mv "$out/$name.img.xz.part" "$out/$name.img.xz"
    (cd "$out" && sha256sum "$name.img.xz" >"$name.img.xz.sha256")
    ls -l "$out/$name.img.xz" >&2
    image_xz="$out/$name.img.xz"
}

# --docker: the files belong to the caller, not to root.
chown_outputs() { [ -z "${CHIBIO_IMAGE_OWNER:-}" ] || chown -R "$CHIBIO_IMAGE_OWNER" "$@"; }

# The version of the base: bump it with every change of this script that
# changes the result, and record the new base in deploy/base-image.txt.
BASE_VERSION=1
# The 2021 Chi.Bio OS image.
FROM_NAME=ChiBio-OS-2021-06-18.img
FROM_URL="https://www.dropbox.com/s/ehj2sqh6v4omoht/ChiBio-OS-2021-06-18.img.xz?dl=1"
FROM_SHA256_XZ=ed83bb07063516d8e08e9f19bda9d019f2c0c8dd383bd95bcff59794a1260094
FROM_SHA256_IMG=3b6cd3ca5b4365c3023e634aac56121be83286cfca3ec435bf74635cd631084e

# Kept at the 2021 image's versions (apt-mark hold): the kernel image and
# module packages, the board's overlays, customizations and USB gadget
# set-up, u-boot tools, initramfs-tools.
HOLD_RE='^(linux-image-.*|linux-headers-.*|linux-base|.*-modules-4\.19\..*|bbb\.io-kernel-.*|bb-cape-overlays|bb-customizations|bb-usb-gadgets|u-boot.*|initramfs-tools.*|ti-cmem.*|device-tree-compiler)$'
# Purged: web servers, IDE and Node.js; Python; compilers and development
# packages; rsyslog (the journal is the log); Wi-Fi and Bluetooth (firmware,
# tools, wpasupplicant; the device is wired, user 2026-12-18); firmware of the
# BeagleBone AI's SoC (DRA7: ipumm, vpdma); libraries nothing uses any more
# (left by numpy, Python, rsyslog, the compilers, image tools); sound, video,
# modem and industrial-I/O tools; isc-dhcp-client (connman does DHCP);
# tools nobody uses on the device (btrfs, CAN, iperf, X11 forwarding, ...;
# user 2026-12-18: gnupg, screen, tmux and moreutils stay); other unused
# packages.
PURGE_RE='^(nginx|nginx-.*|libnginx-mod-.*|bonescript|bone101|c9-core-installer|bb-node-red-installer|doc-beaglebone-getting-started|mjpg-streamer|nodejs|nodejs-doc|npm|libnode.*|node-.*|gyp|python|python2.*|python3|python3\..*|python-.*|python3-.*|libpython.*|dh-python|build-essential|gcc|gcc-8|g\+\+|g\+\+-8|cpp|cpp-8|binutils.*|libbinutils|libc6-dev|libc-dev-bin|libstdc\+\+-8-dev|libgcc-8-dev|linux-libc-dev|manpages-dev|autoconf|automake|autotools-dev|libtool|pkg-config|make|dpkg-dev|.*-dev|pru-software-support-package|ti-pru-cgt-installer|librobotcontrol|rsyslog|git|git-man|pastebinit|cloud-guest-utils|lsb-release|firmware-.*|bb-wl18xx-firmware|bb-bbai-firmware|wpasupplicant|hostapd|iw|crda|wireless-regdb|wireless-tools|rfkill|bluez|bluealsa|bluetooth|ipumm-dra7xx-installer|vpdma-dra7xx-installer|libgfortran5|liblapack3|libblas3|libgd3|libtiff5|libwebp6|libjpeg62-turbo|libfreetype6|libfontconfig1|fontconfig-config|fonts-dejavu-core|libpng16-16|libxpm4|libjbig0|libxslt1\.1|libjs-jquery|javascript-common|libcurl3-gnutls|libmpdec2|liblognorm5|libfastjson4|libestr0|libasan5|libubsan1|libisl19|libmpc3|libmpfr6|libcc1-0|m4|libsigsegv2|patch|alsa-utils|libasound2|libasound2-data|libsamplerate0|libfftw3-single3|v4l-utils|libv4l-0|libv4lconvert0|libv4l2rds0|ppp|pps-tools|libpcap0\.8|libiio-utils|libiio0|libserialport0|btrfs-progs|can-utils|iperf|nethogs|tio|hexedit|lzop|tasksel|tasksel-data|ssl-cert|xauth|libx11-6|libx11-data|libxext6|libxmuu1|libxcb1|libxau6|libxdmcp6|linux-cpupower|libcpupower1|libpci3|isc-dhcp-client|isc-dhcp-common)$'
# Installed in addition.
INSTALL=(sshfs)
# Must still be installed at the end (boot, network, access).
REQUIRED=(systemd udev connman bb-usb-gadgets bb-customizations bb-cape-overlays dnsmasq
    openssh-server avahi-daemon bind9-host sudo apt gnupg i2c-tools curl wget less nano vim sshfs
    screen tmux htop moreutils perl)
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
        *) die "usage: $0 [--from FILE] [--out DIR] [--work DIR] [--no-zero] [--keep-work] [--docker]" ;;
    esac
    shift
done
[ -z "$from" ] || [ -f "$from" ] || die "--from $from: no such file"
[ -z "$from" ] || from="$(realpath "$from")"
out="$(realpath -m "${out:-dist}")"
work="$(realpath -m "${work:-$out/work}")"
name="chibiosq-base-$BASE_VERSION"

if [ "$docker" = 1 ]; then
    mkdir -p "$out" "$work"
    DOCKER_VOLS=(-v "$out:$out" -v "$work:$work")
    args=(--out "$out" --work "$work")
    [ -z "$from" ] || { DOCKER_VOLS+=(-v "$from:$from:ro"); args+=(--from "$from"); }
    [ "$zero" = 1 ] || args+=(--no-zero)
    [ "$keep" = 0 ] || args+=(--keep-work)
    run_in_docker "${args[@]}"
fi
need_root
mkdir -p "$out" "$work"

if [ -z "$from" ]; then
    from="$work/$FROM_NAME.xz"
    if [ ! -f "$from" ]; then
        log "downloading the original from Dropbox"
        curl -fL --retry 5 --retry-delay 10 -o "$from.part" "$FROM_URL"
        mv "$from.part" "$from"
    fi
fi
log "checking $from"
sum="$(sha256_of "$from")"
case "$from" in
    *.xz) [ "$sum" = "$FROM_SHA256_XZ" ] || die "$from: sha256 $sum, expected $FROM_SHA256_XZ" ;;
    *) [ "$sum" = "$FROM_SHA256_IMG" ] || die "$from: sha256 $sum, expected $FROM_SHA256_IMG" ;;
esac
open_image "$from" "$work/$name.img" "$work"
# The old kernel's initrd, which no package owns (uEnv.txt boots $KERNEL);
# then /boot is recorded again for the comparison at the end.
rm -f "$R/boot/initrd.img-4.19.94-ti-r50"
boot_manifest >"$work/boot-before.sha256"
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
# Files no package owns: the git history of BeagleBoard's boot scripts (git is
# gone), a display cape's 10 MB test video.
rm -rf "$R/opt/scripts/.git" "$R/opt/scripts/device/bone/capes/DLPDLCR2000/nhd_test.mp4"
# Wi-Fi firmware no package owns (BeagleBone Black Wireless, BeagleBone AI).
for d in brcm ti-connectivity; do
    [ -d "$R/lib/firmware/$d" ] && ! ch dpkg -S "/lib/firmware/$d" >/dev/null 2>&1 && rm -rf "${R:?}/lib/firmware/$d"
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
# The settings of deploy/journald-chibio.conf (the package's example, usermanual
# 8.3), as on the lab's device.
install -d -m 0755 "$R/etc/systemd/journald.conf.d"
cat >"$R/etc/systemd/journald.conf.d/chibio.conf" <<'EOF'
# Chi.Bio OS image: the journal is the only log store (no rsyslog), kept on
# flash so it survives reboots, with a hard size cap (journald deletes its
# oldest files to stay within it; small daily files, so it deletes 1 MB at a
# time). docs/usermanual.md, 8.3.
[Journal]
Storage=persistent
Compress=yes
MaxFileSec=1day
SystemMaxFileSize=1M
SystemMaxUse=32M
SystemKeepFree=200M
ForwardToSyslog=no
EOF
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
# eth0 belongs to connman alone (DHCP): ifupdown sets up only lo. On the lab's
# device a static eth0 here competed with connman (networking.service failed).
cfg="$(cat "$R/etc/network/interfaces" "$R"/etc/network/interfaces.d/* 2>/dev/null | grep -E '^\s*(auto|allow-[a-z]+|iface|mapping)\s' | grep -vwE 'lo' || true)"
[ -z "$cfg" ] || die "/etc/network/interfaces(.d) configures more than lo: $cfg"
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
close_image "$out" "$name" "$zero"
chown_outputs "$out" "$work"
echo "$image_xz"
