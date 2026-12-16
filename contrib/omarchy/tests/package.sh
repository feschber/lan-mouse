#!/usr/bin/env bash
# An offline pacman transaction in a throwaway root. No sudo or live hooks.
set -euo pipefail
if (( $# < 1 || $# > 2 || EUID == 0 )); then
  echo "Run as a regular user: $0 <fork.pkg.tar.zst> [stock.pkg.tar.zst]" >&2
  exit 2
fi
fork=$(realpath -e -- "$1")
stock=${2:+$(realpath -e -- "$2")}
[[ $(pacman -Qp "$fork" | cut -d' ' -f1) == lan-mouse-omarchy ]]
if [[ -n $stock ]]; then [[ $(pacman -Qp "$stock" | cut -d' ' -f1) == lan-mouse ]]; fi
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root=$work/root
mkdir -p "$root"/{db,cache,hooks} "$work/runtime"
chmod 700 "$work/runtime"
export HOME=$root/home/fixture XDG_RUNTIME_DIR=$work/runtime
export XDG_CONFIG_HOME=$HOME/.config DBUS_SESSION_BUS_ADDRESS=unix:path=$work/no-bus
unset WAYLAND_DISPLAY DISPLAY HYPRLAND_INSTANCE_SIGNATURE
mkdir -p "$XDG_CONFIG_HOME"/{lan-mouse,systemd/user,omarchy}
printf 'port = 4242\n' > "$XDG_CONFIG_HOME/lan-mouse/config.toml"
printf 'staged credential\n' > "$XDG_CONFIG_HOME/lan-mouse/lan-mouse.pem"
printf '[Service]\nExecStart=/usr/bin/lan-mouse daemon\n' > "$XDG_CONFIG_HOME/systemd/user/lan-mouse.service"
cp "${OMARCHY_PATH:-/usr/share/omarchy}/config/omarchy/shell.json" "$XDG_CONFIG_HOME/omarchy/shell.json"
sha256sum "$XDG_CONFIG_HOME"/{lan-mouse/*,systemd/user/lan-mouse.service,omarchy/shell.json} > "$work/before"

# Only the two explicitly supplied local archives can be used here. The
# empty database has no dependency packages, repositories or hooks.
printf '[options]\nArchitecture = auto\nLocalFileSigLevel = Optional\n' > "$work/pacman.conf"
staged_pacman() {
  fakeroot -- pacman --root "$root" --config "$work/pacman.conf" \
    --dbpath "$root/db" --cachedir "$root/cache" --hookdir "$root/hooks" \
    --logfile "$work/pacman.log" --color never "$@"
}
install_package() {
  # Confirm the conflict swap and transaction only in this private root.
  printf 'y\ny\ny\n' | staged_pacman -Udd --noscriptlet --noprogressbar "$1"
}
if [[ -n $stock ]]; then install_package "$stock"; fi
install_package "$fork"
staged_pacman -Qk lan-mouse-omarchy
sha256sum --check "$work/before"

bin=$root/usr/bin
unit=$root/usr/lib/systemd/user/lan-mouse.service
share=$root/usr/share/lan-mouse-omarchy/jackmhny.lan-mouse
[[ -x $bin/lan-mouse && -x $bin/lan-mouse-control && -x $bin/lan-mouse-widget ]]
[[ -s $unit && -s $share/Controller.qml && ! -e $share/watch.py ]]
[[ -s $root/usr/share/licenses/lan-mouse-omarchy/LICENSE ]]
[[ $(<"$root/usr/share/doc/lan-mouse-omarchy/REVISION") =~ ^[a-f0-9]{40}$ ]]
"$bin/lan-mouse" --version
grep -Fxq 'ExecStart=/usr/bin/lan-mouse daemon' "$unit"
grep -Fxq 'NotifyAccess=main' "$unit.d/10-omarchy.conf"
grep -Fxq 'KillSignal=SIGINT' "$unit.d/10-omarchy.conf"
cp -R -- "$unit.d" "$work/"
sed "s|^ExecStart=/usr/bin/|ExecStart=$bin/|" "$unit" > "$work/lan-mouse.service"
systemd-analyze --user --generators=no verify "$work/lan-mouse.service"
omarchy plugin validate "$share"
"$bin/lan-mouse-widget" install --source "$share"
"$bin/lan-mouse-widget" install --source "$share"
jq -e '.bar.layout.centerEnd[0].id == "jackmhny.lan-mouse"' "$XDG_CONFIG_HOME/omarchy/shell.json" >/dev/null
"$bin/lan-mouse-widget" remove
[[ ! -e $XDG_CONFIG_HOME/omarchy/plugins/jackmhny.lan-mouse ]]
jq -es '.[0] == .[1]' "${OMARCHY_PATH:-/usr/share/omarchy}/config/omarchy/shell.json" "$XDG_CONFIG_HOME/omarchy/shell.json" >/dev/null

if [[ -n $stock ]]; then
  install_package "$stock"
  staged_pacman -Qk lan-mouse
  [[ ! -e $unit && ! -e $unit.d && ! -e $bin/lan-mouse-control && ! -e $share ]]
  install_package "$fork"
fi
staged_pacman -Rdd --noconfirm --noscriptlet lan-mouse-omarchy
[[ ! -e $bin/lan-mouse && ! -e $bin/lan-mouse-control && ! -e $bin/lan-mouse-widget && ! -e $unit && ! -e $unit.d && ! -e $share ]]
head -n 3 "$work/before" | sha256sum --check
echo 'Staged package checks passed.'
