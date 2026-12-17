#!/usr/bin/env bash
# Builds the OS image for the device: chibiosq-os-<version>.img.xz, an SD
# card image that flashes the BeagleBone's eMMC when booted. It is the base
# (deploy/build-base.sh: the 2021 Chi.Bio OS image stripped and updated,
# recorded in deploy/base-image.txt) plus the chibiosq package. Used by hand
# and by the release workflow (.github/workflows/release.yml);
# docs/DEVELOPMENT.md, "OS image"; the user's view: docs/usermanual.md, 8.5.
#
#   deploy/build-image.sh --deb FILE [--base FILE [--unrecorded-base]]
#                         [--out DIR] [--work DIR] [--no-zero] [--keep-work]
#                         [--docker]
#
# * --deb: the chibiosq package (deploy/build-deb.sh), armhf.
# * The base: downloaded from the URL in deploy/base-image.txt into the work
#   directory (kept there for later builds), or given with --base; checked
#   against the sha256 recorded there. --unrecorded-base accepts another
#   base (to test a new build-base.sh before recording its result).
# * Runs as root on Linux (loop devices, mount, chroot) with binfmt_misc for
#   armhf (qemu-user-static), or with --docker in a privileged
#   debian:bookworm container (CHIBIO_IMAGE_DOCKER_ARGS adds docker run
#   options). Needs no network apart from the download of the base.
# * What it does to the base:
#   1. Installs the package with dpkg (it needs only systemd and
#      init-system-helpers, both in the base); it enables chibiosq and
#      chibiosq-web.
#   2. The web interface on port 80 (CHIBIO_LISTEN in /etc/default/chibiosq)
#      and a DNS-SD announcement of it (/etc/avahi/services/chibiosq.service).
#   3. /usr/share/doc/chibiosq-os/SOURCES: where the sources of the image's
#      software are; the apt repository of the Chi.Bio software
#      (/etc/apt/sources.list.d/chibiosq.list, suite stable; its key from
#      deploy/apt/ in /usr/share/keyrings/).
#   4. Checks (kernel and boot unchanged, units, dpkg), the clean-up for
#      publishing (as in build-base.sh), free space trimmed (--no-zero skips
#      it), fsck, xz -9e.
# * Output: <out>/chibiosq-os-<version>.img.xz, .sha256 and .manifest.txt,
#   <version> the package's (~ written as -).
set -euo pipefail
umask 022
deploy_dir="$(dirname "$(realpath "$0")")"

KERNEL=4.19.94-ti-r61
# sha256 of /boot/vmlinuz-$KERNEL in the 2021 Chi.Bio OS image and on the
# lab's device: a Chi.Bio rebuild of BeagleBoard's kernel with a shorter I2C
# timeout (docs/kernel.md); BeagleBoard's package of the same name is a
# different file.
KERNEL_SHA256=0ccc299f6fa2b9da34163653828f651f53c097c9f3ee190432b7a762a6c667b8

die() { echo "$(basename "$0" .sh): $*" >&2; exit 1; }
log() { echo "== $*" >&2; }

# Re-runs this script in a privileged debian:bookworm container, with
# deploy/ mounted at /deploy (base-image.txt) and the volumes in DOCKER_VOLS; the outputs
# belong to the caller (CHIBIO_IMAGE_OWNER). Paths must be absolute.
run_in_docker() {
    local deploy script
    deploy="$(dirname "$(realpath "$0")")"
    script="$(basename "$0")"
    # shellcheck disable=SC2086  # extra docker options, word-split on purpose
    exec docker run --rm --privileged ${CHIBIO_IMAGE_DOCKER_ARGS:-} -v "$deploy:/deploy:ro" "${DOCKER_VOLS[@]}" \
        -e CHIBIO_IMAGE_OWNER="$(id -u):$(id -g)" debian:bookworm bash -c '
        set -e
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            xz-utils fdisk e2fsprogs util-linux mount curl ca-certificates qemu-user-static >/dev/null
        script="$1"; shift
        exec bash "/deploy/$script" "$@"' run-in-docker "$script" "$@"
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

# deploy/base-image.txt: one line "NAME SHA256 URL" (comments with #).
read -r BASE_FILE BASE_SHA256 BASE_URL < <(grep -v '^\s*#' "$deploy_dir/base-image.txt" | grep . | head -1)
[ -n "${BASE_URL:-}" ] || die "deploy/base-image.txt: expected NAME SHA256 URL"

deb="" base="" unrecorded=0 out="" work="" zero=1 docker=0
while [ $# -gt 0 ]; do
    case "$1" in
        --deb) deb="$2"; shift ;;
        --base) base="$2"; shift ;;
        --unrecorded-base) unrecorded=1 ;;
        --out) out="$2"; shift ;;
        --work) work="$2"; shift ;;
        --no-zero) zero=0 ;;
        --keep-work) keep=1 ;;
        --docker) docker=1 ;;
        *) die "usage: $0 --deb FILE [--base FILE [--unrecorded-base]] [--out DIR] [--work DIR] [--no-zero] [--keep-work] [--docker]" ;;
    esac
    shift
done
[ -n "$deb" ] && [ -f "$deb" ] || die "--deb FILE: the chibiosq package (deploy/build-deb.sh)"
deb="$(realpath "$deb")"
out="$(realpath -m "${out:-dist}")"
work="$(realpath -m "${work:-$out/work}")"
[ -z "$base" ] || base="$(realpath "$base")"

if [ "$docker" = 1 ]; then
    mkdir -p "$out" "$work"
    DOCKER_VOLS=(-v "$deb:$deb:ro" -v "$out:$out" -v "$work:$work")
    args=(--deb "$deb" --out "$out" --work "$work")
    [ -z "$base" ] || { DOCKER_VOLS+=(-v "$base:$base:ro"); args+=(--base "$base"); }
    [ "$unrecorded" = 0 ] || args+=(--unrecorded-base)
    [ "$zero" = 1 ] || args+=(--no-zero)
    [ "$keep" = 0 ] || args+=(--keep-work)
    run_in_docker "${args[@]}"
fi
need_root
command -v dpkg-deb >/dev/null || die "missing tool: dpkg-deb"
version="$(dpkg-deb -f "$deb" Version)"
[ "$(dpkg-deb -f "$deb" Package)" = chibiosq ] || die "$deb is not the chibiosq package"
[ "$(dpkg-deb -f "$deb" Architecture)" = armhf ] || die "$deb is not armhf"
cargo_version="${version/\~/-}"
name="chibiosq-os-$cargo_version"
mkdir -p "$out" "$work"

# --- the base -----------------------------------------------------------------
if [ -z "$base" ]; then
    base="$work/$BASE_FILE"
    if [ ! -f "$base" ]; then
        log "downloading the base $BASE_URL"
        curl -fL --retry 5 --retry-delay 10 -o "$base.part" "$BASE_URL"
        mv "$base.part" "$base"
    fi
fi
log "checking $base"
sum="$(sha256_of "$base")"
if [ "$sum" != "$BASE_SHA256" ]; then
    [ "$unrecorded" = 1 ] || die "$base: sha256 $sum; deploy/base-image.txt records $BASE_FILE $BASE_SHA256 (--unrecorded-base to use it anyway)"
    log "WARNING: base not recorded in deploy/base-image.txt (sha256 $sum)"
fi
base_name="$(basename "$base")"
open_image "$base" "$work/$name.img" "$work"
used_before="$(df_used)"

# --- 1. the package ---------------------------------------------------------------
log "installing $(basename "$deb")"
cp "$deb" "$R/tmp/chibiosq.deb"
ch dpkg -i /tmp/chibiosq.deb >&2
rm -f "$R/tmp/chibiosq.deb"

# --- 2. port 80, DNS-SD -------------------------------------------------------------
sed -i 's|^#\?CHIBIO_LISTEN=.*|CHIBIO_LISTEN=0.0.0.0:80|' "$R/etc/default/chibiosq"
sed -i '1a # chibiosq OS image: the web interface on port 80 (CHIBIO_LISTEN below).' "$R/etc/default/chibiosq"
grep -q '^CHIBIO_LISTEN=0.0.0.0:80$' "$R/etc/default/chibiosq" || die "/etc/default/chibiosq: CHIBIO_LISTEN not set"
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

# --- 3. sources ---------------------------------------------------------------------
install -d -m 0755 "$R/usr/share/doc/chibiosq-os"
cat >"$R/usr/share/doc/chibiosq-os/SOURCES" <<EOF
chibiosq OS image $version (deploy/build-image.sh of https://github.com/fgp/ChiBioSquared)

Base: $base_name (deploy/build-base.sh), made from the Chi.Bio OS image
of 2021-06-18 (BeagleBoard.org Debian 10 IoT image 2020-08-25).

Sources of the software in this image:
* Linux kernel $KERNEL (GPL-2.0), as in the Chi.Bio OS image of 2021: built
  by the Chi.Bio project from BeagleBoard's tree, tag $KERNEL,
  https://github.com/beagleboard/linux/tree/$KERNEL
  (per the Chi.Bio forum with the I2C driver's timeout shortened to about
  50 ms). Device tree overlays: https://github.com/beagleboard/bb.org-overlays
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

# --- the apt repository of the Chi.Bio software ----------------------------------------
# apt update && apt upgrade then also updates chibiosq (suite stable: final
# releases; testing: alpha, beta and rc too). docs/usermanual.md, 8.2.
log "apt repository https://fgp.github.io/ChiBioSquared/debian (stable)"
install -D -m 0644 "$deploy_dir/apt/chibiosq-archive-keyring.gpg" "$R/usr/share/keyrings/chibiosq-archive-keyring.gpg"
cat >"$R/etc/apt/sources.list.d/chibiosq.list" <<'EOF'
# chibiosq OS image: the apt repository of the Chi.Bio software (ChiBioSquared).
# Suites: stable (final releases), testing (also alpha, beta and rc releases).
# docs/usermanual.md, 8.2.
deb [arch=armhf signed-by=/usr/share/keyrings/chibiosq-archive-keyring.gpg] https://fgp.github.io/ChiBioSquared/debian stable main
EOF

# --- 4. checks, clean-up, compression --------------------------------------------------
log "checks"
check_kernel_unchanged "$work"
[ "$(ch dpkg-query -W -f '${db:Status-Abbrev}' chibiosq)" = "ii " ] || die "chibiosq not installed"
for u in chibiosq.service chibiosq-web.service avahi-daemon.service connman.service ssh.service generic-board-startup.service systemd-timesyncd.service; do
    [ "$(ch systemctl is-enabled "$u" 2>/dev/null)" = enabled ] || die "$u not enabled"
done
ch dpkg --audit >&2 || die "dpkg --audit"

clean_for_publishing "$work"
used_after="$(df_used)"
log "used: ${used_before} MB before, ${used_after} MB after"
{
    echo "image: $name.img.xz"
    echo "base: $base_name (sha256 $sum)"
    echo "chibiosq: $version"
    echo "kernel: $KERNEL (vmlinuz sha256 $KERNEL_SHA256)"
    echo "used: ${used_before} MB -> ${used_after} MB"
} >"$out/$name.manifest.txt"
close_image "$out" "$name" "$zero"
chown_outputs "$out" "$work"
echo "$image_xz"
