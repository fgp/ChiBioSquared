#!/usr/bin/env bash
# Builds the OS image for the device: chibiosq-os-<version>.img.xz, an SD
# card image that flashes the BeagleBone's eMMC when booted. Used by hand
# and by the release workflow (.github/workflows/release.yml);
# docs/DEVELOPMENT.md, "OS image"; the user's view: docs/usermanual.md, 8.5.
#
#   deploy/build-image.sh --deb FILE [--base FILE | --base-url URL]
#                         [--out DIR] [--work DIR] [--hostname NAME]
#                         [--no-zero] [--keep-work] [--docker]
#                         [--device-setting NAME]...
#
# * Base: the Chi.Bio OS image of 2021-06-18 (BeagleBoard.org Debian 10 IoT
#   2020-08-25, kernel 4.19.94-ti-r61, one ext4 partition; an eMMC flasher).
#   Given as a file (.img or .img.xz) or a URL; checked against the sha256
#   sums below.
# * --deb: the chibiosq package (deploy/build-deb.sh).
# * Runs as root on Linux (loop devices, mount, chroot) with binfmt_misc for
#   armhf (qemu-user-static; the F flag, as docker/setup-qemu-action and
#   Debian/Ubuntu's qemu-user-static register it; without it qemu-arm-static
#   is copied into the chroot). --docker runs the build in a privileged
#   debian:bookworm container instead (for a machine where you are in the
#   docker group but not root); paths must then be absolute or relative to
#   the current directory; CHIBIO_IMAGE_DOCKER_ARGS adds docker run options
#   (e.g. "--cpuset-cpus 2-7 --memory 8g").
# * What it does to the base, in order (each step logs what it did):
#   1. apt: archive.debian.org for buster (deb.debian.org no longer has it),
#      BeagleBoard's repository (repos.rcn-ee.com) commented out (it ships
#      kernels and board packages for newer kernels).
#   2. Kernel and boot: the kernel 4.19.94-ti-r61 of the base (a Chi.Bio
#      rebuild of BeagleBoard's kernel whose I2C driver gives up a failed
#      transfer after ~50 ms instead of ~2 s; docs/hal.md) stays exactly as
#      it is (its vmlinuz sha256 below is checked). apt-mark hold on every
#      kernel/boot/firmware package (HOLD_RE), an apt pin that forbids
#      installing any other kernel package (/etc/apt/preferences.d/
#      chibiosq-kernel), update-initramfs off during the build; /boot and
#      /lib/modules are compared before and after (the build fails on any
#      change).
#   3. Removed: the legacy software (/root/chibio, the copy in /home/debian),
#      the web servers and IDE of the base (nginx, bonescript, Cloud9,
#      Node-RED, Node.js), Python 2 and 3 with the pip packages in
#      /usr/local, compilers and -dev packages, rsyslog, git, other unused
#      packages (PURGE_RE), then apt-get autoremove --purge.
#   4. apt-get full-upgrade to the last Debian 10 (buster, buster-updates,
#      buster/updates security), with the holds in place; sshfs installed.
#   5. chibiosq installed (enables chibiosq and chibiosq-web); the web UI on
#      port 80 (/etc/default/chibiosq); host name (default chibio, so
#      chibio.local over mDNS) and a DNS-SD announcement of the web UI
#      (/etc/avahi/services/chibiosq.service).
#   6. Device settings: settings of the lab's device that the image takes
#      over, each a function device_<NAME> below, applied only when switched
#      on with --device-setting NAME or listed in DEVICE_SETTINGS once the
#      user has confirmed it. Available and confirmed: journald (the journal
#      on flash, capped: without it logs would live only in RAM).
#   7. Clean-up for publishing: SSH host keys removed (regenerated at first
#      boot: /etc/ssh/ssh.regenerate, BeagleBoard's generic-board-startup),
#      /etc/machine-id emptied, logs, apt lists and caches, shell histories,
#      /tmp emptied. The default passwords of the base are not changed.
#   8. Free space trimmed (zeros; --no-zero skips it), fsck, xz -T0.
# * Network: as the base image: connman runs DHCP on eth0, the USB gadget
#   network (192.168.7.2 / 192.168.6.2, dnsmasq serves the PC side) comes from
#   bb-usb-gadgets; /etc/network/interfaces only has lo.
# * Output: <out>/chibiosq-os-<version>.img.xz and .sha256, <version> the
#   package's (~ written as -). The work directory keeps an apt package
#   cache (apt-cache/) between builds; the uncompressed image is deleted
#   unless --keep-work.
set -euo pipefail
umask 022

# The base image (Chi.Bio OS of 2021-06-18).
BASE_NAME=ChiBio-OS-2021-06-18.img
BASE_SHA256_XZ=ed83bb07063516d8e08e9f19bda9d019f2c0c8dd383bd95bcff59794a1260094
BASE_SHA256_IMG=3b6cd3ca5b4365c3023e634aac56121be83286cfca3ec435bf74635cd631084e
KERNEL=4.19.94-ti-r61
# sha256 of /boot/vmlinuz-$KERNEL in the base and on the lab's device (the
# Chi.Bio rebuild; BeagleBoard's package of the same name is a different file).
KERNEL_SHA256=0ccc299f6fa2b9da34163653828f651f53c097c9f3ee190432b7a762a6c667b8

# Kept at the base's versions (apt-mark hold): the kernel image and module
# packages, the board's overlays, customizations, USB gadget set-up and
# firmware, u-boot tools, initramfs-tools.
HOLD_RE='^(linux-image-.*|linux-headers-.*|linux-base|.*-modules-4\.19\..*|bbb\.io-kernel-.*|bb-cape-overlays|bb-customizations|bb-usb-gadgets|bb-wl18xx-firmware|bb-bbai-firmware|u-boot.*|initramfs-tools.*|firmware-.*|ti-cmem.*|ipumm-.*|vpdma-.*|device-tree-compiler)$'
# Purged: web servers, IDE and Node.js; Python; compilers and development
# packages; rsyslog (the journal is the log); other unused packages.
PURGE_RE='^(nginx|nginx-.*|libnginx-mod-.*|bonescript|bone101|c9-core-installer|bb-node-red-installer|doc-beaglebone-getting-started|mjpg-streamer|nodejs|nodejs-doc|npm|libnode.*|node-.*|gyp|python|python2.*|python3|python3\..*|python-.*|python3-.*|libpython.*|dh-python|build-essential|gcc|gcc-8|g\+\+|g\+\+-8|cpp|cpp-8|binutils.*|libbinutils|libc6-dev|libc-dev-bin|libstdc\+\+-8-dev|libgcc-8-dev|linux-libc-dev|manpages-dev|autoconf|automake|autotools-dev|libtool|pkg-config|make|dpkg-dev|.*-dev|pru-software-support-package|ti-pru-cgt-installer|librobotcontrol|rsyslog|git|git-man|pastebinit|cloud-guest-utils|lsb-release)$'
# Installed in addition.
INSTALL=(sshfs)
# Must still be installed at the end (boot, network, access).
REQUIRED=(systemd udev connman bb-usb-gadgets bb-customizations bb-cape-overlays dnsmasq
    wpasupplicant openssh-server avahi-daemon sudo apt i2c-tools curl wget less nano sshfs chibiosq)
# Settings taken over from the lab's device that the user has confirmed (each
# a function device_<name> below; --device-setting adds one for a build).
# journald: confirmed 2026-12-18.
DEVICE_SETTINGS=(journald)

die() { echo "build-image: $*" >&2; exit 1; }
log() { echo "== $*" >&2; }

base="" base_url="" deb="" out="" work="" hostname=chibio zero=1 keep=0 docker=0
while [ $# -gt 0 ]; do
    case "$1" in
        --base) base="$2"; shift ;;
        --base-url) base_url="$2"; shift ;;
        --deb) deb="$2"; shift ;;
        --out) out="$2"; shift ;;
        --work) work="$2"; shift ;;
        --hostname) hostname="$2"; shift ;;
        --no-zero) zero=0 ;;
        --keep-work) keep=1 ;;
        --docker) docker=1 ;;
        --device-setting) DEVICE_SETTINGS+=("$2"); shift ;;
        *) die "usage: $0 --deb FILE [--base FILE | --base-url URL] [--out DIR] [--work DIR] [--hostname NAME] [--no-zero] [--keep-work] [--docker] [--device-setting NAME]..." ;;
    esac
    shift
done
[ -n "$deb" ] && [ -f "$deb" ] || die "--deb FILE: the chibiosq package (deploy/build-deb.sh)"
[ -n "$base" ] || [ -n "$base_url" ] || die "--base FILE or --base-url URL"
for s in "${DEVICE_SETTINGS[@]}"; do
    case "$s" in journald) ;; *) die "unknown device setting: $s" ;; esac
done
mapfile -t DEVICE_SETTINGS < <(printf '%s\n' "${DEVICE_SETTINGS[@]}" | sort -u)
[[ "$hostname" =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?$ ]] || die "bad host name: $hostname"
out="$(realpath -m "${out:-dist}")"
work="$(realpath -m "${work:-$out/work}")"
deb="$(realpath "$deb")"
[ -z "$base" ] || base="$(realpath "$base")"
self="$(realpath "${BASH_SOURCE[0]}")"

if [ "$docker" = 1 ]; then
    mkdir -p "$out" "$work"
    vols=(-v "$self:/build-image.sh:ro" -v "$deb:$deb:ro" -v "$out:$out" -v "$work:$work")
    [ -z "$base" ] || vols+=(-v "$base:$base:ro")
    args=(--deb "$deb" --out "$out" --work "$work" --hostname "$hostname")
    [ -z "$base" ] || args+=(--base "$base")
    [ -z "$base_url" ] || args+=(--base-url "$base_url")
    [ "$zero" = 1 ] || args+=(--no-zero)
    [ "$keep" = 0 ] || args+=(--keep-work)
    for s in "${DEVICE_SETTINGS[@]}"; do args+=(--device-setting "$s"); done
    # shellcheck disable=SC2086  # extra docker options, word-split on purpose
    exec docker run --rm --privileged ${CHIBIO_IMAGE_DOCKER_ARGS:-} "${vols[@]}" \
        -e CHIBIO_IMAGE_OWNER="$(id -u):$(id -g)" debian:bookworm bash -c '
        set -e
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            xz-utils fdisk e2fsprogs util-linux mount curl ca-certificates qemu-user-static >/dev/null
        exec bash /build-image.sh "$@"' build-image "${args[@]}"
fi

[ "$(id -u)" = 0 ] || die "needs root (loop devices, mount, chroot); or use --docker"
for t in losetup mount chroot sfdisk e2fsck xz sha256sum fstrim dpkg-deb; do
    command -v "$t" >/dev/null || die "missing tool: $t"
done
[ -e /proc/sys/fs/binfmt_misc/status ] || mount -t binfmt_misc binfmt_misc /proc/sys/fs/binfmt_misc 2>/dev/null || true
grep -qs '^enabled' /proc/sys/fs/binfmt_misc/qemu-arm || die "no binfmt_misc handler for armhf (qemu-user-static, docker/setup-qemu-action)"

version="$(dpkg-deb -f "$deb" Version)"
[ "$(dpkg-deb -f "$deb" Package)" = chibiosq ] || die "$deb is not the chibiosq package"
[ "$(dpkg-deb -f "$deb" Architecture)" = armhf ] || die "$deb is not armhf"
cargo_version="${version/\~/-}"
name="chibiosq-os-${version//\~/-}"
mkdir -p "$out" "$work/apt-cache/partial"
img="$work/$name.img"
mnt="$work/mnt"
loop=""

cleanup() {
    set +e
    if [ -n "$loop" ]; then
        for m in var/cache/apt/archives tmp run dev/pts dev sys proc; do
            mountpoint -q "$mnt/$m" && umount -l "$mnt/$m"
        done
        mountpoint -q "$mnt" && umount "$mnt"
        losetup -d "$loop"
    fi
    [ "$keep" = 1 ] || rm -f "$img"
}
trap cleanup EXIT

# --- the base image ---------------------------------------------------------
if [ -z "$base" ]; then
    case "$base_url" in *.xz|*.xz\?*) base="$work/$BASE_NAME.xz" ;; *) base="$work/$BASE_NAME" ;; esac
    if [ ! -f "$base" ]; then
        log "downloading the base image"
        curl -fL --retry 5 --retry-delay 10 -o "$base.part" "$base_url"
        mv "$base.part" "$base"
    fi
fi
log "checking $base"
sum="$(sha256sum "$base" | cut -d' ' -f1)"
case "$base" in
    *.xz) [ "$sum" = "$BASE_SHA256_XZ" ] || die "$base: sha256 $sum, expected $BASE_SHA256_XZ" ;;
    *) [ "$sum" = "$BASE_SHA256_IMG" ] || die "$base: sha256 $sum, expected $BASE_SHA256_IMG" ;;
esac
log "copying the base image to $img"
rm -f "$img"
case "$base" in
    *.xz) xz -dc -T0 "$base" | dd of="$img" bs=4M iflag=fullblock conv=sparse status=none ;;
    *) cp --sparse=always "$base" "$img" ;;
esac

# The root file system: the first (only) partition.
start="$(sfdisk -d "$img" | sed -n 's/^.*img1 : start= *\([0-9]*\),.*/\1/p')"
[ -n "$start" ] || die "no partition 1 in $img"
loop="$(losetup -f --show -o $((start * 512)) "$img")"
mkdir -p "$mnt"
mount "$loop" "$mnt"
R="$mnt"

# --- chroot -----------------------------------------------------------------
mount -t proc proc "$R/proc"
mount --rbind /sys "$R/sys"
mount --bind /dev "$R/dev"
mount --bind /dev/pts "$R/dev/pts"
mount -t tmpfs tmpfs "$R/run"
mount -t tmpfs tmpfs "$R/tmp"
mount --bind "$work/apt-cache" "$R/var/cache/apt/archives"
# Name resolution: the base's /etc/resolv.conf is a link into /run (connman).
if [ -L "$R/etc/resolv.conf" ]; then
    t="$(readlink "$R/etc/resolv.conf")"
    case "$t" in /run/*) mkdir -p "$R$(dirname "$t")"; cat /etc/resolv.conf >"$R$t" ;; *) die "unexpected /etc/resolv.conf -> $t" ;; esac
else
    die "expected /etc/resolv.conf to be a link (connman)"
fi
qemu_copied=0
if ! grep -qs '^flags:.*F' /proc/sys/fs/binfmt_misc/qemu-arm; then
    command -v qemu-arm-static >/dev/null || die "binfmt for armhf without the F flag, and no qemu-arm-static to copy"
    cp "$(command -v qemu-arm-static)" "$R/usr/bin/qemu-arm-static"
    qemu_copied=1
fi
ch() { chroot "$R" env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin LANG=C.UTF-8 DEBIAN_FRONTEND=noninteractive "$@"; }
apt_get() { ch apt-get -y -q -o Dpkg::Options::=--force-confold -o Dpkg::Options::=--force-confdef "$@"; }
[ "$(ch uname -m)" = armv7l ] || die "the chroot does not run armhf binaries"
printf '#!/bin/sh\n# build-image.sh: no service starts in the chroot\nexit 101\n' >"$R/usr/sbin/policy-rc.d"
chmod 0755 "$R/usr/sbin/policy-rc.d"

df_used() { df -m --output=used "$R" | tail -1 | tr -d ' '; }
used_before="$(df_used)"

# --- 2. kernel and boot: record, hold, pin ----------------------------------
manifest() {
    (cd "$R" && find boot lib/modules -xdev -type f -print0 | sort -z | xargs -0 sha256sum \
        && find boot lib/modules -xdev -type l -printf '%p -> %l\n' | sort)
}
manifest >"$work/boot-before.sha256"
grep -q "^uname_r=$KERNEL\$" "$R/boot/uEnv.txt" || die "the base's uEnv.txt does not boot $KERNEL"
[ "$(sha256sum <"$R/boot/vmlinuz-$KERNEL" | cut -d' ' -f1)" = "$KERNEL_SHA256" ] || die "the base's vmlinuz-$KERNEL is not the Chi.Bio build"
[ "$(ls "$R/lib/modules")" = "$KERNEL" ] || die "the base has other kernels' modules: $(ls "$R/lib/modules")"
initramfs_conf="$R/etc/initramfs-tools/update-initramfs.conf"
cp -p "$initramfs_conf" "$work/update-initramfs.conf.orig"
sed -i 's/^update_initramfs=.*/update_initramfs=no/' "$initramfs_conf"

# --- 1. apt sources -----------------------------------------------------------
log "apt: archive.debian.org; repos.rcn-ee.com off"
sed -i -e 's|http://deb.debian.org/debian-security|http://archive.debian.org/debian-security|' \
       -e 's|http://deb.debian.org/debian|http://archive.debian.org/debian|' \
       -e 's|^deb \(.*repos\.rcn-ee\.com.*\)$|# chibiosq OS image: off (it ships kernels and board packages for newer kernels; the kernel is held)\n#deb \1|' \
       "$R/etc/apt/sources.list"
grep -q '^deb http://archive.debian.org/debian buster ' "$R/etc/apt/sources.list" || die "sources.list: no buster archive line"
! grep -rqs '^deb .*rcn-ee' "$R/etc/apt/sources.list" "$R/etc/apt/sources.list.d" || die "repos.rcn-ee.com still on"
ch apt-get update -q >&2

pkgs() { ch dpkg-query -W -f '${db:Status-Abbrev} ${Package}\n' | awk '$1 ~ /^.i/ {print $2}'; }
mapfile -t hold < <(pkgs | grep -E "$HOLD_RE" || true)
log "holding ${#hold[@]} packages: ${hold[*]}"
ch apt-mark hold "${hold[@]}" >/dev/null
cat >"$R/etc/apt/preferences.d/chibiosq-kernel" <<'EOF'
# chibiosq OS image: the device runs a Chi.Bio build of the kernel
# 4.19.94-ti-r61 (a shorter I2C timeout), which no package provides. No
# kernel package may be installed, not even linux-image-4.19.94-ti-r61
# (BeagleBoard's stock build of the same name would replace it); apt-mark
# showhold lists the held kernel and board packages too.
# docs/usermanual.md, 8.5.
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
# The base holds some of them (c9-core-installer, with a pin).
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
# Enable links the purged packages left (the base enabled them by hand).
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

# --- 5. chibiosq ----------------------------------------------------------------
log "installing $(basename "$deb")"
cp "$deb" "$R/tmp/chibiosq.deb"
apt_get install --no-install-recommends /tmp/chibiosq.deb >&2
rm -f "$R/tmp/chibiosq.deb"
ch apt-get -s autoremove --purge | sed -n 's/^Purg \([^ ]*\).*/\1/p' >"$work/autoremove.txt"
log "autoremove: $(tr '\n' ' ' <"$work/autoremove.txt")"
apt_get autoremove --purge >&2

sed -i 's|^#\?CHIBIO_LISTEN=.*|CHIBIO_LISTEN=0.0.0.0:80|' "$R/etc/default/chibiosq"
sed -i '1a # chibiosq OS image: the web interface on port 80 (CHIBIO_LISTEN below).' "$R/etc/default/chibiosq"
grep -q '^CHIBIO_LISTEN=0.0.0.0:80$' "$R/etc/default/chibiosq" || die "/etc/default/chibiosq: CHIBIO_LISTEN not set"

log "host name $hostname"
echo "$hostname" >"$R/etc/hostname"
sed -i "s/^127\.0\.1\.1\s.*/127.0.1.1\t$hostname.localdomain\t$hostname/" "$R/etc/hosts"
grep -q "^127\.0\.1\.1.*\b$hostname\$" "$R/etc/hosts" || die "/etc/hosts: no 127.0.1.1 line"
mkdir -p "$R/etc/avahi/services"
cat >"$R/etc/avahi/services/chibiosq.service" <<'EOF'
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<!-- chibiosq OS image: announces the Chi.Bio web interface (DNS-SD, port 80:
     CHIBIO_LISTEN in /etc/default/chibiosq). -->
<service-group>
  <name replace-wildcards="yes">Chi.Bio (%h)</name>
  <service>
    <type>_http._tcp</type>
    <port>80</port>
    <txt-record>path=/</txt-record>
  </service>
</service-group>
EOF

# Where the sources of the image's software are (GPL): the kernel is a
# Chi.Bio rebuild of BeagleBoard's, the rest Debian 10's and BeagleBoard's
# packages.
install -d -m 0755 "$R/usr/share/doc/chibiosq-os"
cat >"$R/usr/share/doc/chibiosq-os/SOURCES" <<EOF
chibiosq OS image $version (deploy/build-image.sh of https://github.com/fgp/ChiBioSquared)

Base: $BASE_NAME (Chi.Bio OS; BeagleBoard.org Debian 10 IoT image 2020-08-25).

Sources of the software in this image:
* Linux kernel $KERNEL (GPL-2.0), as in the base: a rebuild by the Chi.Bio
  project of BeagleBoard's tree, tag $KERNEL,
  https://github.com/beagleboard/linux/tree/$KERNEL
  with the I2C driver's timeout shortened (to about 50 ms; announced with
  Chi.Bio OS 2021-04-06). The changed source has not been published by the
  Chi.Bio project. Device tree overlays:
  https://github.com/beagleboard/bb.org-overlays
* Boot loader (U-Boot, GPL-2.0) and /opt/scripts (BeagleBoard's boot and
  eMMC flasher scripts): https://github.com/beagleboard/u-boot,
  https://github.com/RobertCNelson/boot-scripts
* Debian 10 packages: the source package of each (dpkg -l lists names and
  versions) on https://snapshot.debian.org/ and archive.debian.org
  (deb-src http://archive.debian.org/debian buster main contrib non-free).
* BeagleBoard's packages (versions with "rcnee" or "~buster+"): the
  repository http://repos.rcn-ee.com/debian/ (deb-src ... buster main).
* chibiosq (GPL-3.0-only): https://github.com/fgp/ChiBioSquared, tag
  v$cargo_version.
The copyright files of all packages are in /usr/share/doc/<package>/copyright.
EOF

# --- 6. device settings (confirmed by the user) ---------------------------------
# The journal on flash with a size cap, as on the lab's device
# (deploy/journald-chibio.conf; docs/usermanual.md, 8.3).
device_journald() {
    install -D -m 0644 "$R/usr/share/doc/chibiosq/examples/journald-chibio.conf" \
        "$R/etc/systemd/journald.conf.d/chibio.conf"
    ch install -d -m 2755 -g systemd-journal /var/log/journal
}
for s in "${DEVICE_SETTINGS[@]}"; do
    log "device setting: $s"
    "device_$s"
done

# --- checks -------------------------------------------------------------------------
log "checks"
manifest >"$work/boot-after.sha256"
if ! cmp -s "$work/boot-before.sha256" "$work/boot-after.sha256"; then
    diff "$work/boot-before.sha256" "$work/boot-after.sha256" >&2 || true
    die "/boot or /lib/modules changed"
fi
[ "$(ls "$R/lib/modules")" = "$KERNEL" ] || die "other kernels' modules: $(ls "$R/lib/modules")"
grep -q "^uname_r=$KERNEL\$" "$R/boot/uEnv.txt" || die "uEnv.txt changed"
held="$(ch apt-mark showhold)"
for p in "${hold[@]}"; do grep -qx "$p" <<<"$held" || die "$p no longer held"; done
missing=()
for p in "${REQUIRED[@]}" "${hold[@]}"; do pkgs | grep -qx "$p" || missing+=("$p"); done
[ ${#missing[@]} = 0 ] || die "not installed: ${missing[*]}"
left="$(pkgs | grep -E "$PURGE_RE" | grep -vx chibiosq || true)"
[ -z "$left" ] || die "still installed: $left"
for p in linux-image-armmp "linux-image-$KERNEL"; do
    ch apt-get -s install "$p" >/dev/null 2>&1 && die "the kernel pin does not block $p"
done
for u in chibiosq.service chibiosq-web.service avahi-daemon.service connman.service ssh.service generic-board-startup.service systemd-timesyncd.service; do
    [ "$(ch systemctl is-enabled "$u" 2>/dev/null)" = enabled ] || die "$u not enabled"
done
for u in nginx.service bonescript.socket cloud9.socket nodered.socket rsyslog.service chibio-legacy.service; do
    [ -e "$R/lib/systemd/system/$u" ] || [ -e "$R/etc/systemd/system/$u" ] && die "$u still there"
done
[ ! -e "$R/root/chibio" ] && [ ! -e "$R/home/debian/app.py" ] || die "legacy software still there"
ch dpkg --audit >&2 || die "dpkg --audit"

# --- 7. clean-up --------------------------------------------------------------------
log "clean-up"
cp -p "$work/update-initramfs.conf.orig" "$initramfs_conf"
rm -f "$R/usr/sbin/policy-rc.d"
[ "$qemu_copied" = 0 ] || rm -f "$R/usr/bin/qemu-arm-static"
ch apt-get clean
rm -rf "$R"/var/lib/apt/lists/* "$R"/var/cache/apt/*.bin "$R"/var/cache/debconf/*-old "$R"/var/lib/dpkg/*-old
# SSH host keys: regenerated at first boot (generic-board-startup; the eMMC
# flasher sets the flag too).
rm -f "$R"/etc/ssh/ssh_host_*
touch "$R/etc/ssh/ssh.regenerate"
# machine-id: empty, generated at first boot; D-Bus falls back to it.
: >"$R/etc/machine-id"
rm -f "$R/var/lib/dbus/machine-id" "$R/var/lib/systemd/random-seed"
# Logs, histories, temporary files.
find "$R/var/log" -type f \( -name '*.gz' -o -name '*.[0-9]' -o -name '*.old' \) -delete
find "$R/var/log" -type f -exec truncate -s 0 {} +
rm -f "$R"/root/.bash_history "$R"/home/*/.bash_history "$R"/root/.viminfo "$R"/home/*/.viminfo \
      "$R"/root/.lesshst "$R"/home/*/.lesshst "$R"/root/.wget-hsts "$R"/home/*/.wget-hsts
rm -rf "$R"/root/.gnupg "$R"/home/*/.gnupg "$R"/home/debian/.gitconfig "${R:?}"/var/tmp/* "$R"/var/backups/*
# The clock starts no earlier than the build (fake-hwclock).
date -u '+%Y-%m-%d %H:%M:%S' >"$R/etc/fake-hwclock.data"

used_after="$(df_used)"
log "used: ${used_before} MB before, ${used_after} MB after"
{
    echo "image: $name.img.xz"
    echo "base: $BASE_NAME (sha256 of .img: $BASE_SHA256_IMG)"
    echo "chibiosq: $version"
    echo "kernel: $KERNEL (held: ${hold[*]})"
    echo "purged: ${purge[*]}"
    echo "autoremoved: $(tr '\n' ' ' <"$work/autoremove.txt")"
    echo "device settings: ${DEVICE_SETTINGS[*]:-none}"
    echo "upgraded:"
    sed -n 's/^Inst \([^ ]*\) \[\([^]]*\)\] (\([^ ]*\) .*/  \1 \2 -> \3/p' "$work/upgrade.txt"
    echo "installed:"
    sed -n 's/^Inst \([^ ]*\) (\([^ ]*\) .*/  \1 \2/p' "$work/upgrade.txt"
    echo "used: ${used_before} MB -> ${used_after} MB"
} >"$out/$name.manifest.txt"

# --- 8. trim, unmount, compress ------------------------------------------------------
for m in var/cache/apt/archives tmp run dev/pts dev sys proc; do umount -l "$R/$m"; done
if [ "$zero" = 1 ]; then
    log "trimming free space"
    fstrim -v "$R" >&2
fi
umount "$R"
e2fsck -fy "$loop" >&2 || [ $? -le 1 ] || die "e2fsck"
losetup -d "$loop"
loop=""
log "compressing"
xz -T0 -6 -c "$img" >"$out/$name.img.xz.part"
mv "$out/$name.img.xz.part" "$out/$name.img.xz"
(cd "$out" && sha256sum "$name.img.xz" >"$name.img.xz.sha256")
# --docker: the files belong to the caller, not to root.
[ -z "${CHIBIO_IMAGE_OWNER:-}" ] || chown -R "$CHIBIO_IMAGE_OWNER" "$out" "$work"
ls -l "$out/$name.img.xz" >&2
echo "$out/$name.img.xz"
