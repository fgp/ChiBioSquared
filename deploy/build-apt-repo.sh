#!/usr/bin/env bash
# Builds the apt repository of the chibiosq packages from a directory of
# .deb files: the tree under <out>/debian/ that GitHub Pages serves at
# https://fgp.github.io/ChiBioSquared/debian/ (docs/DEVELOPMENT.md, "apt
# repository"; the user's view: docs/usermanual.md, 8.2). Used by the release
# workflow, which downloads the .deb of every published v* release first.
#
#   deploy/build-apt-repo.sh DEBDIR OUTDIR
#
# * Suites: stable (final releases only: no ~alpha, ~beta or ~rc in the
#   version) and testing (all). One component, main; one architecture, armhf.
# * Signed with the key in GNUPGHOME (the workflow imports the secret
#   APT_SIGNING_KEY): InRelease and Release.gpg. Without a secret key the
#   repository is built unsigned (for tests) and the script says so.
# * Also writes the public key (deploy/apt/chibiosq-archive-keyring.gpg and
#   .asc) next to the suites, and a short index.html.
# Needs apt-ftparchive (apt-utils) and gpg.
set -euo pipefail
debdir="$(realpath "$1")"
out="$(realpath -m "$2")"
here="$(dirname "$(realpath "$0")")"
repo="$out/debian"
rm -rf "$repo"
mkdir -p "$repo/pool/main/c/chibiosq"
shopt -s nullglob
debs=("$debdir"/chibiosq_*_armhf.deb)
[ ${#debs[@]} -gt 0 ] || { echo "build-apt-repo: no chibiosq_*_armhf.deb in $debdir" >&2; exit 1; }
cp "${debs[@]}" "$repo/pool/main/c/chibiosq/"
cd "$repo"
# testing: everything; stable: the stanzas whose version has no pre-release part.
apt-ftparchive packages pool >"$out/all.Packages"
for suite in stable testing; do
    d="dists/$suite/main/binary-armhf"
    mkdir -p "$d"
    if [ "$suite" = stable ]; then
        awk 'BEGIN { RS = ""; ORS = "\n\n" } !/\nVersion: [^\n]*~(alpha|beta|rc)/' "$out/all.Packages" >"$d/Packages"
    else
        cp "$out/all.Packages" "$d/Packages"
    fi
    gzip -9nk "$d/Packages"
    apt-ftparchive \
        -o APT::FTPArchive::Release::Origin=ChiBioSquared \
        -o APT::FTPArchive::Release::Label="Chi.Bio OS" \
        -o APT::FTPArchive::Release::Suite="$suite" \
        -o APT::FTPArchive::Release::Codename="$suite" \
        -o APT::FTPArchive::Release::Architectures=armhf \
        -o APT::FTPArchive::Release::Components=main \
        -o APT::FTPArchive::Release::Description="chibiosq packages ($suite), https://github.com/fgp/ChiBioSquared" \
        release "dists/$suite" >"$out/Release"
    mv "$out/Release" "dists/$suite/Release"
    if gpg --list-secret-keys --with-colons 2>/dev/null | grep -q '^sec'; then
        gpg --batch --yes --clearsign -o "dists/$suite/InRelease" "dists/$suite/Release"
        gpg --batch --yes --armor --detach-sign -o "dists/$suite/Release.gpg" "dists/$suite/Release"
    else
        echo "build-apt-repo: no secret key in GNUPGHOME: $suite is NOT signed" >&2
    fi
    echo "$suite: $(grep -c '^Package:' "$d/Packages") package version(s)" >&2
done
rm -f "$out/all.Packages"
cp "$here/apt/chibiosq-archive-keyring.gpg" "$here/apt/chibiosq-archive-keyring.asc" "$repo/"
cat >"$out/index.html" <<'HTML'
<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>ChiBioSquared</title></head>
<body>
<h1>ChiBioSquared</h1>
<p>Control software for Chi.Bio bioreactors: <a href="https://github.com/fgp/ChiBioSquared">github.com/fgp/ChiBioSquared</a>.</p>
<p>apt repository for the device (BeagleBone Black, Debian 10, armhf): <a href="debian/">debian/</a>, suites <code>stable</code> and <code>testing</code>,
signed with <a href="debian/chibiosq-archive-keyring.asc">this key</a>. Set-up: docs/usermanual.md, section 8.2.</p>
</body></html>
HTML
