#!/usr/bin/env bash
# Builds the Debian package of the whole stack for the device (BeagleBone
# Black, Debian 10, armhf): chibiosq_<version>_armhf.deb. Used locally and by
# the release workflow (.github/workflows/release.yml); docs/DEVELOPMENT.md,
# "Debian package".
#
#   deploy/build-deb.sh [--no-build] [--out DIR]
#
# * Builds the release binaries (deploy/build.sh, only the packaged crates)
#   unless --no-build, from $CARGO_TARGET_DIR (default target).
# * Version: [workspace.package] version of Cargo.toml, a semver pre-release
#   mapped so that it sorts before the release (0.9.0-alpha.1 ->
#   0.9.0~alpha.1).
# * Layout (FHS):
#     /usr/lib/chibiosq/          the supervisor and its children, the web
#                                 (CHIBIO_DEB_LIB_BINS in env.sh)
#     /usr/lib/chibiosq/scripts/  the system script library (scripts/std)
#     /usr/bin/                   chibioctl (CHIBIO_DEB_USER_BINS)
#     /lib/systemd/system/        chibiosq.service, chibiosq-web.service:
#                                 deploy/'s units with the binary paths
#                                 rewritten from /root/chibio/bin/ to
#                                 /usr/lib/chibiosq/
#     /etc/default/chibiosq       conffile (deploy/chibiosq.default)
#     /usr/share/doc/chibiosq/    copyright, changelog, journald example
#   Maintainer scripts and control file: deploy/debian/. /var/lib/chibiosq is
#   created by postinst (and kept on purge).
# * Not packaged: chibio-hal-client, chibio-hal-diag (development and
#   bring-up tools; deploy.sh still deploys them), chibio-script-test and the
#   fault-campaign tools.
# * Needs dpkg-deb >= 1.19 (--root-owner-group). Compression: xz (Debian 10's
#   dpkg cannot read zstd, Ubuntu's default). Timestamps: SOURCE_DATE_EPOCH,
#   default the time of the last commit, so a rebuild of the same commit gives
#   the same package.
set -euo pipefail
umask 022
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"
cd "$CHIBIO_ROOT"

build=1
outdir="${CARGO_TARGET_DIR:-target}/deb"
while [ $# -gt 0 ]; do
    case "$1" in
        --no-build) build=0 ;;
        --out) outdir="$2"; shift ;;
        *) echo "usage: $0 [--no-build] [--out DIR]" >&2; exit 2 ;;
    esac
    shift
done

# The workspace version: the first `version = "..."` after [workspace.package].
cargo_version="$(awk '
    /^\[/ { in_pkg = ($0 == "[workspace.package]") }
    in_pkg && /^version *=/ { gsub(/^version *= *"|".*$/, ""); print; exit }
' Cargo.toml)"
[ -n "$cargo_version" ] || { echo "no [workspace.package] version in Cargo.toml" >&2; exit 1; }
# semver: MAJOR.MINOR.PATCH[-PRE][+BUILD]; Debian sorts "~" before anything,
# so 0.9.0~alpha.1 < 0.9.0. Only the first "-" starts the pre-release.
deb_version="${cargo_version/-/\~}"
case "$deb_version" in
    *[!0-9A-Za-z.+~]*) echo "version $cargo_version does not map to a Debian version ($deb_version)" >&2; exit 1 ;;
esac

if [ "$build" = 1 ]; then
    args=()
    for c in "${CHIBIO_DEB_CRATES[@]}"; do args+=(-p "$c"); done
    deploy/build.sh "${args[@]}" >&2   # stdout: only the package's path
fi

bin="${CARGO_TARGET_DIR:-target}/$CHIBIO_TARGET/release"
for b in "${CHIBIO_DEB_LIB_BINS[@]}" "${CHIBIO_DEB_USER_BINS[@]}"; do
    [ -f "$bin/$b" ] || { echo "missing $bin/$b (build first: deploy/build.sh)" >&2; exit 1; }
    desc="$(file -b "$bin/$b")"
    case "$desc" in
        *ARM*"statically linked"*", stripped"*) ;;
        *) echo "not a stripped static armv7 binary: $bin/$b ($desc)" >&2; exit 1 ;;
    esac
done

export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || date +%s)}"

mkdir -p "$outdir"
stage="$(mktemp -d "${outdir%/}/stage.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
chmod 0755 "$stage"
root="$stage/chibiosq"
mkdir -p "$root"

for b in "${CHIBIO_DEB_LIB_BINS[@]}"; do
    install -D -m 0755 "$bin/$b" "$root/usr/lib/chibiosq/$b"
done
for b in "${CHIBIO_DEB_USER_BINS[@]}"; do
    install -D -m 0755 "$bin/$b" "$root/usr/bin/$b"
done
(cd scripts && find std -type f -name '*.rhai' | sort) | while read -r f; do
    install -D -m 0644 "scripts/$f" "$root/usr/lib/chibiosq/scripts/$f"
done

# The units: deploy/'s, which development set-ups install in
# /etc/systemd/system with the binaries in /root/chibio/bin.
for u in chibiosq.service chibiosq-web.service; do
    dst="$root/lib/systemd/system/$u"
    install -d -m 0755 "$(dirname "$dst")"
    {
        echo "# Installed by the chibiosq package: deploy/$u of the source, with the"
        echo "# binaries in /usr/lib/chibiosq/ (deploy/build-deb.sh). Local changes:"
        echo "# systemctl edit $(basename "$u" .service) (a drop-in), not this file."
        sed -e 's|^ExecStart=/root/chibio/bin/|ExecStart=/usr/lib/chibiosq/|' \
            -e 's|^WorkingDirectory=/root/chibio$|WorkingDirectory=/var/lib/chibiosq|' \
            "deploy/$u"
    } >"$dst"
    chmod 0644 "$dst"
    if grep -n '^[^#]*/root/chibio' "$dst" >&2; then
        echo "deploy/$u: a /root/chibio path left after the rewrite (above)" >&2
        exit 1
    fi
    grep -q '^ExecStart=/usr/lib/chibiosq/' "$dst" || { echo "deploy/$u: no ExecStart rewritten" >&2; exit 1; }
done

install -D -m 0644 deploy/chibiosq.default "$root/etc/default/chibiosq"

doc="$root/usr/share/doc/chibiosq"
install -D -m 0644 deploy/debian/copyright "$doc/copyright"
install -D -m 0644 deploy/journald-chibio.conf "$doc/examples/journald-chibio.conf"
# A native package's changelog: one entry for this version.
{
    echo "chibiosq ($deb_version) unstable; urgency=medium"
    echo
    echo "  * Built from commit $(git rev-parse --short HEAD 2>/dev/null || echo unknown)."
    echo "    The changes are in the git history of the source."
    echo
    echo " -- $(sed -n 's/^Maintainer: //p' deploy/debian/control.in)  $(date -u -R -d "@$SOURCE_DATE_EPOCH")"
} | gzip -9n >"$doc/changelog.gz"
chmod 0644 "$doc/changelog.gz"
install -D -m 0644 deploy/debian/lintian-overrides "$root/usr/share/lintian/overrides/chibiosq"

install -d -m 0755 "$root/DEBIAN"
installed_size="$(du -sk --apparent-size --exclude=DEBIAN "$root" | cut -f1)"
sed -e "s/@VERSION@/$deb_version/" -e "s/@INSTALLED_SIZE@/$installed_size/" \
    deploy/debian/control.in >"$root/DEBIAN/control"
install -m 0644 deploy/debian/conffiles "$root/DEBIAN/conffiles"
for s in postinst prerm postrm; do
    install -m 0755 "deploy/debian/$s" "$root/DEBIAN/$s"
done
# md5sums without the conffiles (as dh_md5sums).
(cd "$root" && find . \( -path ./DEBIAN -o -path ./etc \) -prune -o -type f -printf '%P\0' | sort -z | xargs -0 md5sum) \
    >"$root/DEBIAN/md5sums"
chmod 0644 "$root/DEBIAN/md5sums"

find "$root" -type d -exec chmod 0755 {} +
find "$root" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

deb="${outdir%/}/chibiosq_${deb_version}_armhf.deb"
dpkg-deb --root-owner-group -Zxz -z6 --build "$root" "$deb" >/dev/null
echo "$deb"
ls -l "$deb" >&2
echo "installed size: ${installed_size} KiB" >&2
