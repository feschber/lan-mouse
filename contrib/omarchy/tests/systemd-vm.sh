#!/usr/bin/env bash
# Boot a disposable Arch initramfs with only loopback, no disks and no desktop.
set -euo pipefail
if (( $# != 1 || EUID == 0 )); then
  echo "Run as a regular user: $0 <lan-mouse-omarchy.pkg.tar.zst>" >&2
  exit 2
fi
archive=$(realpath -e -- "$1")
[[ $(pacman -Qp "$archive" | cut -d' ' -f1) == lan-mouse-omarchy ]]
kernel=${KERNEL:-/usr/lib/modules/$(uname -r)/vmlinuz}
[[ -r $kernel && -w /dev/kvm ]] || { echo 'Need a readable kernel and KVM access' >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
guest=$work/guest
mkdir -p "$guest"/{usr/{bin,lib/systemd,share/dbus-1},etc/systemd/user.conf.d,proc,sys,dev,run,tmp,root}
ln -s usr/bin "$guest/bin"
ln -s usr/lib "$guest/lib"
ln -s usr/lib "$guest/lib64"
bsdtar -xf "$archive" -C "$guest" usr/bin/lan-mouse usr/bin/lan-mouse-control usr/lib/systemd/user
install -m755 "$(dirname -- "$0")/systemd-init.sh" "$guest/init"
cp -L /usr/bin/{bash,mount,dbus-daemon,systemctl,ip,sleep,cat,mkdir,chmod,ln,mv,grep,sha256sum,cut,tail,base64,sed,cp} "$guest/usr/bin/"
cp -L /usr/lib/systemd/{systemd,systemd-executor,systemd-shutdown} "$guest/usr/lib/systemd/"
cp /usr/share/dbus-1/session.conf "$guest/usr/share/dbus-1/"
cp -L /usr/lib/os-release "$guest/etc/os-release"
printf 'root:x:0:0:root:/root:/bin/bash\n' >"$guest/etc/passwd"
printf 'root:x:0:\n' >"$guest/etc/group"
printf '0123abcd0123abcd0123abcd0123abcd\n' >"$guest/etc/machine-id"
printf '[Manager]\nDefaultStandardOutput=tty\nDefaultStandardError=tty\n' >"$guest/etc/systemd/user.conf.d/guest.conf"

# Supply the session targets and bus that normally come from a desktop login.
units=$guest/usr/lib/systemd/user
for target in basic graphical-session-pre graphical-session fixture; do
  printf '[Unit]\nDescription=Isolated target\nDefaultDependencies=no\n' > "$units/$target.target"
done
printf 'Wants=basic.target graphical-session.target dbus.service\n' >> "$units/fixture.target"
cat > "$units/dbus.socket" <<'UNIT'
[Unit]
DefaultDependencies=no
[Socket]
ListenStream=%t/bus
UNIT
cat > "$units/dbus.service" <<'UNIT'
[Unit]
DefaultDependencies=no
Requires=dbus.socket
After=dbus.socket
[Service]
ExecStart=/usr/bin/dbus-daemon --session --address=systemd: --nofork --nopidfile --systemd-activation
UNIT

# Include the installed libraries for these programs, never the host's /etc,
# home, runtime directory or session bus.
ldd "$guest"/usr/bin/* /usr/lib/systemd/{systemd,systemd-executor,systemd-shutdown} |
  awk '/=> \// { print $3 } /^[[:space:]]*\// && /\(0x/ { print $1 }' | sort -u > "$work/libs"
while read -r file; do
  install -Dm755 "$file" "$guest$file"
done < "$work/libs"
bsdtar --format=newc --uid 0 --gid 0 -cf - -C "$guest" . | zstd -q -T3 -1 -o "$work/initramfs.zst"

timeout 75 qemu-system-x86_64 -enable-kvm -cpu host -smp 2 -m 1536 -nodefaults \
  -display none -serial stdio -no-reboot -nic none -kernel "$kernel" -initrd "$work/initramfs.zst" \
  -append 'console=ttyS0 panic=1 quiet loglevel=3 lanmousetest=1' \
  </dev/null >"$work/log" 2>&1 || { tail -70 "$work/log"; exit 1; }
grep -q '== VM PASSED ==' "$work/log" || { tail -70 "$work/log"; exit 1; }
grep 'PASSED ==' "$work/log"
