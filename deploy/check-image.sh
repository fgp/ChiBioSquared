#!/usr/bin/env bash
# Checks an OS image built by deploy/build-image.sh offline, without booting
# it (docs/DEVELOPMENT.md, "OS image"):
#
#   deploy/check-image.sh [--docker] [--no-sim] [--base] IMAGE(.img|.img.xz)
#
# --base checks a base (deploy/build-base.sh) instead: everything below
# except what the package brings (its units, CHIBIO_LISTEN, DNS-SD record,
# the stack on the simulator).
#
# * Units: chibiosq, chibiosq-web and the base services the device needs are
#   enabled; the removed services (nginx, BoneScript, Cloud9, Node-RED,
#   rsyslog, the legacy service) are gone.
# * Packages: chibiosq installed and configured, the purged groups gone, the
#   kernel and boot packages held, the kernel pin and the apt sources.
# * Kernel: only 4.19.94-ti-r61 in /boot and /lib/modules, uEnv.txt boots it
#   and still runs the eMMC flasher.
# * Configuration: host name, /etc/default/chibiosq, the DNS-SD record,
#   network (connman alone on eth0, /etc/network/interfaces only lo).
# * Publishing: no SSH host keys (regeneration flagged), empty machine-id, no
#   logs, histories, apt lists or package caches, no legacy software.
# * Unless --no-sim: systemd-analyze verify of the units, and the packaged
#   stack run on the simulator in the armhf chroot (chibioctl status, the
#   web UI answering).
# Prints one line per check (ok / FAIL) and the used size; exits 1 if any
# check failed. Runs as root (loop device, chroot; binfmt for armhf), or with
# --docker in a privileged debian:bookworm container.
set -euo pipefail

docker=0 sim=1 base=0 img=""
while [ $# -gt 0 ]; do
    case "$1" in
        --docker) docker=1 ;;
        --no-sim) sim=0 ;;
        --base) base=1; sim=0 ;;
        -*) echo "usage: $0 [--docker] [--no-sim] [--base] IMAGE" >&2; exit 2 ;;
        *) img="$1" ;;
    esac
    shift
done
[ -n "$img" ] && [ -f "$img" ] || { echo "usage: $0 [--docker] [--no-sim] [--base] IMAGE" >&2; exit 2; }
img="$(realpath "$img")"
self="$(realpath "${BASH_SOURCE[0]}")"

if [ "$docker" = 1 ]; then
    args=("$img"); [ "$sim" = 1 ] || args=(--no-sim "$img"); [ "$base" = 0 ] || args=(--base "$img")
    # shellcheck disable=SC2086  # extra docker options, word-split on purpose
    exec docker run --rm --privileged ${CHIBIO_IMAGE_DOCKER_ARGS:-} -v "$self:/check-image.sh:ro" \
        -v "$img:$img:ro" debian:bookworm bash -c '
        set -e
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            xz-utils fdisk util-linux mount curl ca-certificates >/dev/null
        exec bash /check-image.sh "$@"' check-image "${args[@]}"
fi
[ "$(id -u)" = 0 ] || { echo "needs root, or --docker" >&2; exit 2; }
[ -e /proc/sys/fs/binfmt_misc/status ] || mount -t binfmt_misc binfmt_misc /proc/sys/fs/binfmt_misc 2>/dev/null || true

KERNEL=4.19.94-ti-r61
KERNEL_SHA256=0ccc299f6fa2b9da34163653828f651f53c097c9f3ee190432b7a762a6c667b8  # the Chi.Bio build (build-base.sh)
tmp="$(mktemp -d)"
R="$tmp/root"
loop=""
cleanup() {
    set +e
    for m in run tmp dev sys proc; do mountpoint -q "$R/$m" && umount -l "$R/$m"; done
    mountpoint -q "$R" && umount "$R"
    [ -z "$loop" ] || losetup -d "$loop"
    rm -rf "$tmp"
}
trap cleanup EXIT

raw="$img"
case "$img" in
    *.xz) raw="$tmp/image.img"; xz -dc -T0 "$img" | dd of="$raw" bs=4M iflag=fullblock conv=sparse status=none ;;
esac
start="$(sfdisk -d "$raw" | sed -n 's/^.*img1 : start= *\([0-9]*\),.*/\1/p')"
loop="$(losetup -f --show -r -o $((start * 512)) "$raw")"
mkdir -p "$R"
# Read-only, except for the chroot's /tmp and /run (tmpfs) in the sim test.
mount -o ro,noload "$loop" "$R"

failed=0
ok() { echo "ok    $*"; }
fail() { echo "FAIL  $*"; failed=1; }
check() { local what="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$what"; else fail "$what"; fi; }
ch() { chroot "$R" env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin LANG=C.UTF-8 "$@"; }
pkgs="$(ch dpkg-query -W -f '${db:Status-Abbrev} ${Package}\n' | awk '$1 ~ /^.i/ {print $2}')"
has_pkg() { grep -qx "$1" <<<"$pkgs"; }
# Enabled: a link to the unit in some .wants directory of /etc/systemd/system.
enabled() { find "$R/etc/systemd/system" -path '*.wants/*' -name "$1" | grep -q .; }
unit_exists() { [ -e "$R/lib/systemd/system/$1" ] || [ -e "$R/etc/systemd/system/$1" ]; }

echo "== units"
pkg_units=(chibiosq.service chibiosq-web.service); [ "$base" = 0 ] || pkg_units=()
for u in "${pkg_units[@]}" connman.service avahi-daemon.service ssh.service \
         generic-board-startup.service systemd-timesyncd.service; do
    check "$u enabled" enabled "$u"
done
for u in nginx.service bonescript.service bonescript-autorun.service bonescript.socket cloud9.service \
         cloud9.socket nodered.service nodered.socket rsyslog.service syslog.service chibio-legacy.service; do
    check "$u absent" eval "! unit_exists $u && ! enabled $u"
done
for u in systemd-networkd.service NetworkManager.service dhcpcd.service; do
    check "$u not enabled (connman alone on eth0)" eval "! enabled $u"
done
check "no dangling unit links in /etc/systemd/system" eval "[ -z \"\$(ch find /etc/systemd/system -xtype l)\" ]"

echo "== packages"
if [ "$base" = 0 ]; then
    check "chibiosq installed ($(ch dpkg-query -W -f '${Version}' chibiosq 2>/dev/null))" eval "ch dpkg-query -W -f '\${db:Status-Abbrev}' chibiosq | grep -q '^ii'"
else
    check "chibiosq not installed (a base)" eval "! has_pkg chibiosq"
fi
for p in systemd udev connman bb-usb-gadgets bb-customizations bb-cape-overlays dnsmasq openssh-server \
         avahi-daemon bind9-host sudo apt gnupg i2c-tools curl wget less nano vim sshfs fake-hwclock \
         screen tmux htop moreutils perl; do
    check "$p installed" has_pkg "$p"
done
for re in '^python' '^libpython' '^node' '^nodejs' '^npm$' '^nginx' '^bonescript' '^bone101' '^c9-core' \
          '^bb-node-red' '^gcc(-8)?$' '^g\+\+' '^cpp' '^binutils' '^build-essential' '^make$' '.*-dev$' \
          '^rsyslog' '^git$' '^ti-pru-cgt' '^firmware-' '^wpasupplicant$' '^hostapd$' '^bluez' '^bluealsa$' '^bb-wl18xx-firmware$' '^bb-bbai-firmware$' '^ipumm-' '^vpdma-' '^alsa-utils$' '^v4l-utils$' '^isc-dhcp-client$' '^btrfs-progs$' '^libgd3$' '^liblapack3$'; do
    check "no packages matching $re" eval "! grep -qE '$re' <<<\"\$pkgs\""
done
check "dpkg --audit clean" eval "[ -z \"\$(ch dpkg --audit)\" ]"
held="$(ch apt-mark showhold)"
for p in linux-image-4.19.94-ti-r50 linux-base bb-cape-overlays bb-customizations bb-usb-gadgets u-boot-tools initramfs-tools; do
    check "$p held" grep -qx "$p" <<<"$held"
done
check "kernel pin (/etc/apt/preferences.d/chibiosq-kernel)" grep -q 'Pin-Priority: -1' "$R/etc/apt/preferences.d/chibiosq-kernel"
# The pin's package patterns (/regex/) must match these names (apt itself is
# tested by build-image.sh while the image still has its package lists).
pin_match() {
    local re
    for re in $(sed -n 's/^Package: *//p' "$R/etc/apt/preferences.d/chibiosq-kernel"); do
        re="${re#/}"; re="${re%/}"
        [[ "$1" =~ $re ]] && return 0
    done
    return 1
}
for p in linux-image-armmp "linux-image-$KERNEL"; do
    check "kernel pin covers $p" pin_match "$p"
done
check "apt: archive.debian.org" grep -q '^deb http://archive.debian.org/debian buster ' "$R/etc/apt/sources.list"
check "apt: repos.rcn-ee.com off" eval "! grep -rqs '^deb .*rcn-ee' $R/etc/apt/sources.list $R/etc/apt/sources.list.d"
check "no backports" eval "! grep -rqs '^deb .*backports' $R/etc/apt/sources.list $R/etc/apt/sources.list.d"

echo "== kernel and boot"
check "vmlinuz-$KERNEL is the Chi.Bio build (sha256)" eval "[ \"\$(sha256sum <$R/boot/vmlinuz-$KERNEL | cut -d' ' -f1)\" = $KERNEL_SHA256 ]"
check "only $KERNEL in /lib/modules" eval "[ \"\$(ls $R/lib/modules)\" = $KERNEL ]"
check "only $KERNEL's vmlinuz in /boot" eval "[ \"\$(cd $R/boot && ls vmlinuz-*)\" = vmlinuz-$KERNEL ]"
check "/boot: only $KERNEL's initrd" eval "[ \"\$(cd $R/boot && ls initrd.img-*)\" = initrd.img-$KERNEL ]"
check "/boot/dtbs: only $KERNEL" eval "[ \"\$(ls $R/boot/dtbs)\" = $KERNEL ]"
check "uEnv.txt: uname_r=$KERNEL" grep -qx "uname_r=$KERNEL" "$R/boot/uEnv.txt"
check "uEnv.txt: eMMC flasher on" grep -qx 'cmdline=init=/opt/scripts/tools/eMMC/init-eMMC-flasher-v3.sh' "$R/boot/uEnv.txt"
check "eMMC flasher and boot scripts present" test -x "$R/opt/scripts/tools/eMMC/init-eMMC-flasher-v3.sh" -a -f "$R/opt/scripts/boot/generic-startup.sh" -a -f "$R/opt/backup/uboot/MLO"
check "initramfs updates on (restored after the build)" grep -qx 'update_initramfs=yes' "$R/etc/initramfs-tools/update-initramfs.conf"

echo "== configuration"
check "host name chibio" eval "[ \"\$(cat $R/etc/hostname)\" = chibio ]"
check "/etc/hosts: 127.0.1.1 chibio" grep -qE '^127\.0\.1\.1\s.*\bchibio$' "$R/etc/hosts"
if [ "$base" = 0 ]; then
check "/etc/default/chibiosq: CHIBIO_LISTEN=0.0.0.0:80" grep -qx 'CHIBIO_LISTEN=0.0.0.0:80' "$R/etc/default/chibiosq"
check "/etc/default/chibiosq: data and script dirs default (FHS)" eval "! grep -qE '^CHIBIO_(DATA_DIR|SYSTEM_SCRIPT_DIR)=' $R/etc/default/chibiosq"
check "DNS-SD record _http._tcp port 80" eval "grep -q '<type>_http._tcp</type>' $R/etc/avahi/services/chibiosq.service && grep -q '<port>80</port>' $R/etc/avahi/services/chibiosq.service"
check "apt repository of chibiosq (stable, signed-by its keyring)" eval "grep -qx 'deb \[arch=armhf signed-by=/usr/share/keyrings/chibiosq-archive-keyring.gpg\] https://fgp.github.io/ChiBioSquared/debian stable main' $R/etc/apt/sources.list.d/chibiosq.list && [ -s $R/usr/share/keyrings/chibiosq-archive-keyring.gpg ]"
check "SOURCES (where the sources are)" grep -q 'beagleboard/linux/tree/' "$R/usr/share/doc/chibiosq-os/SOURCES"
fi
check "avahi on all interfaces" eval "! grep -qE '^(allow|deny)-interfaces' $R/etc/avahi/avahi-daemon.conf"
check "/etc/network/interfaces: only lo" eval "[ \"\$(grep -E '^\s*(auto|iface|allow-)' $R/etc/network/interfaces | grep -v -w lo)\" = '' ] && [ -z \"\$(ls -A $R/etc/network/interfaces.d)\" ]"
check "connman: no saved services (DHCP on eth0 by default)" eval "[ -z \"\$(find $R/var/lib/connman -mindepth 1 -type d)\" ]"
check "connman leaves usb0/usb1 alone" grep -q '^NetworkInterfaceBlacklist=.*usb0,usb1' "$R/etc/connman/main.conf"
check "resolv.conf from connman" eval "[ \"\$(readlink $R/etc/resolv.conf)\" = /run/connman/resolv.conf ]"
check "USB gadget network configured (bb-boot)" grep -q '^USB0_ADDRESS=192.168.7.2' "$R/etc/default/bb-boot"
check "no legacy software" eval "[ ! -e $R/root/chibio ] && ! ls $R/home/debian | grep -qE '^(app.py|static|templates|cb.sh|setup.sh|Adafruit_BBIO)'"
check "no IDE/web server leftovers" eval "[ ! -e $R/opt/cloud9 ] && [ ! -e $R/opt/node-red ] && [ ! -e $R/var/lib/cloud9 ] && [ ! -e $R/usr/local/lib/node_modules ] && [ ! -e $R/etc/nginx ]"
check "no boot-scripts git history, no cape test video" eval "[ ! -e $R/opt/scripts/.git ] && [ ! -e $R/opt/scripts/device/bone/capes/DLPDLCR2000/nhd_test.mp4 ]"
check "no pip packages in /usr/local" eval "[ ! -e $R/usr/local/lib/python3.7 ] && [ ! -e $R/usr/local/lib/python2.7 ]"
check "no policy-rc.d / qemu left from the build" eval "[ ! -e $R/usr/sbin/policy-rc.d ] && [ ! -e $R/usr/bin/qemu-arm-static ]"
check "journal on flash, capped (journald.conf.d/chibio.conf, /var/log/journal)" eval "grep -qx 'Storage=persistent' $R/etc/systemd/journald.conf.d/chibio.conf && grep -qx 'SystemMaxUse=32M' $R/etc/systemd/journald.conf.d/chibio.conf && grep -qx 'SystemMaxFileSize=1M' $R/etc/systemd/journald.conf.d/chibio.conf && [ -d $R/var/log/journal ]"

echo "== secrets and leftovers"
check "no SSH host keys" eval "! ls $R/etc/ssh/ssh_host_* 2>/dev/null | grep -q ."
check "SSH host keys regenerated at first boot (ssh.regenerate)" test -f "$R/etc/ssh/ssh.regenerate"
check "machine-id empty" eval "[ ! -s $R/etc/machine-id ] && [ ! -e $R/var/lib/dbus/machine-id ]"
check "no authorized_keys" eval "! find $R/root $R/home -name authorized_keys | grep -q ."
check "no shell histories" eval "! find $R/root $R/home -name '.*_history' | grep -q ."
check "no log contents" eval "! find $R/var/log -type f -size +0 | grep -q ."
check "no apt lists or package files" eval "[ -z \"\$(ls -A $R/var/lib/apt/lists | grep -v -x -e lock -e partial -e auxfiles)\" ] && [ -z \"\$(find $R/var/cache/apt -name '*.deb' -o -name '*.bin')\" ]"
check "no connman Wi-Fi/ethernet services (credentials, MACs)" eval "! find $R/var/lib/connman -name settings -path '*_*/*' | grep -q ."
check "no Wi-Fi firmware in /lib/firmware (brcm, ti-connectivity)" eval "[ ! -e $R/lib/firmware/brcm ] && [ ! -e $R/lib/firmware/ti-connectivity ]"
check "/tmp and /var/tmp empty" eval "[ -z \"\$(find $R/tmp $R/var/tmp -mindepth 1)\" ]"
check "no random seed" test ! -e "$R/var/lib/systemd/random-seed"

echo "== size"
df -h --output=size,used,avail "$R" | sed 's/^/      /'

if [ "$sim" = 1 ]; then
    mount -t proc proc "$R/proc"
    mount --rbind /sys "$R/sys"
    mount --bind /dev "$R/dev"
    mount -t tmpfs tmpfs "$R/tmp"
    mount -t tmpfs tmpfs "$R/run"
    echo "== systemd-analyze verify"
    out="$(ch systemd-analyze verify /lib/systemd/system/chibiosq.service /lib/systemd/system/chibiosq-web.service \
        /lib/systemd/system/avahi-daemon.service /lib/systemd/system/connman.service \
        /lib/systemd/system/generic-board-startup.service 2>&1 | grep -v -E 'IP firewall|Proceeding WITHOUT firewalling' || true)"
    if [ -z "$out" ]; then ok "units verify"; else fail "units verify: $out"; fi

    echo "== the packaged stack on the simulator (armhf chroot)"
    cat >"$R/tmp/simtest.sh" <<'EOF'
set -u
export CHIBIO_RT=off CHIBIO_SYSTEM_SCRIPT_DIR=/usr/lib/chibiosq/scripts RUST_LOG=warn
mkdir -p /tmp/st /tmp/sd
/usr/lib/chibiosq/chibio-supervisor --backend sim --sim-reactors M0,M2 --socket-dir /tmp/st \
    --data-dir /tmp/sd --no-timedatectl --no-set-system-clock >/tmp/sup.log 2>&1 &
sup=$!
CHIBIO_LISTEN=127.0.0.1:8099 /usr/lib/chibiosq/chibio-web --socket-dir /tmp/st >/tmp/web.log 2>&1 &
web=$!
st=1
for _ in $(seq 1 60); do
    if chibioctl --socket-dir /tmp/st status >/tmp/status.txt 2>&1 && grep -q '^hal/healthy = true' /tmp/status.txt \
        && [ "$(chibioctl --socket-dir /tmp/st hal devices | grep -c ready)" = 2 ]; then st=0; break; fi
    sleep 2
done
code="$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8099/ || true)"
kill "$web"; kill -TERM "$sup"; wait "$sup"; rc=$?
echo "status=$st web=$code supervisor_exit=$rc"
[ "$st" = 0 ] && [ "$code" = 200 ] && [ "$rc" = 0 ]
EOF
    if res="$(ch bash /tmp/simtest.sh 2>&1)"; then ok "stack on the simulator: $res"; else fail "stack on the simulator: $res"; fi
fi

[ "$failed" = 0 ] && echo "all checks passed" || echo "SOME CHECKS FAILED"
exit "$failed"
