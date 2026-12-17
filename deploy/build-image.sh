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
#      software are.
#   4. Checks (kernel and boot unchanged, units, dpkg), the clean-up for
#      publishing (image-lib.sh), free space trimmed (--no-zero skips it),
#      fsck, xz.
# * Output: <out>/chibiosq-os-<version>.img.xz, .sha256 and .manifest.txt,
#   <version> the package's (~ written as -).
set -euo pipefail
umask 022
deploy_dir="$(dirname "$(realpath "$0")")"
. "$deploy_dir/image-lib.sh"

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
path="$(close_image "$out" "$name" "$zero")"
chown_outputs "$out" "$work"
echo "$path"
