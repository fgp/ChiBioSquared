# Shared parts of deploy/build-base.sh and deploy/build-image.sh (sourced,
# not run): the docker wrapper, opening an image's root file system as an
# armhf chroot, the kernel/boot manifest, the clean-up for publishing, and
# closing (trim, fsck, xz, sha256). docs/DEVELOPMENT.md, "OS image".
# shellcheck shell=bash

KERNEL=4.19.94-ti-r61
# sha256 of /boot/vmlinuz-$KERNEL in the 2021 Chi.Bio OS image and on the
# lab's device: a Chi.Bio rebuild of BeagleBoard's kernel with a shorter I2C
# timeout (docs/hal.md); BeagleBoard's package of the same name is a
# different file.
KERNEL_SHA256=0ccc299f6fa2b9da34163653828f651f53c097c9f3ee190432b7a762a6c667b8

die() { echo "$(basename "$0" .sh): $*" >&2; exit 1; }
log() { echo "== $*" >&2; }

# Re-runs the calling script in a privileged debian:bookworm container, with
# deploy/ mounted at /deploy and the volumes in DOCKER_VOLS; the outputs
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
# the file system, writes OUT/NAME.img.xz and its .sha256; prints the path.
close_image() {
    local out="$1" name="$2" zero="$3"
    close_mounts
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
    ls -l "$out/$name.img.xz" >&2
    echo "$out/$name.img.xz"
}

# --docker: the files belong to the caller, not to root.
chown_outputs() { [ -z "${CHIBIO_IMAGE_OWNER:-}" ] || chown -R "$CHIBIO_IMAGE_OWNER" "$@"; }
