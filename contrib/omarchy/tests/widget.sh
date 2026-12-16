#!/usr/bin/env bash
# Run only a private, offscreen Quickshell against a scripted helper.
set -euo pipefail
here=$(dirname -- "$(realpath -- "${BASH_SOURCE[0]}")")
plugin=$(realpath -- "${1:-$here/../jackmhny.lan-mouse}")
omarchy_path=${OMARCHY_PATH:-/usr/share/omarchy}
omarchy plugin validate "$plugin"

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work"/{bin,config,runtime,home/.local/state/omarchy/current}
chmod 700 "$work/runtime"
for item in "$omarchy_path"/shell/*; do
  [[ ${item##*/} == shell.qml ]] || ln -s "$item" "$work/config/"
done
cp "$here/widget.qml" "$work/config/shell.qml"
ln -s "$plugin" "$work/config/plugin"
cat >"$work/bin/lan-mouse-control" <<'HELPER'
#!/usr/bin/env bash
set -eu
[[ $* == watch ]]
exec 9>"$HOME/monitor.lock"
flock -n 9
echo "$$" >> "$HOME/processes"
printf '{"state":"off","error":null}\n'
for state in idle off startFailed connected stopFailed missing external retrying invalid; do
  read -r command
  [[ $command == toggle ]]
  echo "$command" >> "$HOME/commands"
  case $state in
    startFailed) echo '{"state":"off","error":"start"}' ;;
    stopFailed) echo '{"state":"connected","error":"stop"}' ;;
    retrying) echo '{"state":"retrying","error":"start"}' ;;
    invalid) echo '{"state":"<img src=invalid>","error":null}' ;;
    *) printf '{"state":"%s","error":null}\n' "$state" ;;
  esac
done
read -r unexpected
exit 1
HELPER
chmod +x "$work/bin/lan-mouse-control"
for theme in gruvbox catppuccin-latte; do
  ln -sfn "$omarchy_path/themes/$theme" "$work/home/.local/state/omarchy/current/theme"
  : >"$work/home/processes"
  : >"$work/home/commands"
  env -i HOME="$work/home" LANG=C.UTF-8 XDG_RUNTIME_DIR="$work/runtime" \
    OMARCHY_PATH="$omarchy_path" PATH="$work/bin:/usr/bin" \
    QT_QPA_PLATFORM=offscreen QT_QUICK_BACKEND=software \
    timeout 18 dbus-run-session -- quickshell -p "$work/config" --no-color >"$work/log" 2>&1 ||
      { cat "$work/log"; exit 1; }
  if ! grep -q WIDGET_PASS "$work/log" || grep -E 'WIDGET_FAIL|((WARN|ERROR).*(lan-mouse|Controller.qml|BarWidget.qml|shell.qml))' "$work/log"; then
    cat "$work/log"
    exit 1
  fi
  # One shared process, followed by exactly one manual recovery from bad data.
  [[ $(wc -l <"$work/home/processes") == 2 && $(wc -l <"$work/home/commands") == 9 ]]
  flock -w 1 "$work/home/monitor.lock" true
  for state in off idle connected missing; do
    [[ -s $work/home/$state.png ]]
    if [[ -n ${2:-} ]]; then
      mkdir -p -- "$2"
      cp "$work/home/$state.png" "$2/$theme-$state.png"
    fi
  done
  ! cmp -s "$work/home/off.png" "$work/home/idle.png" || exit 1
  ! cmp -s "$work/home/connected.png" "$work/home/idle.png" || exit 1
  ! cmp -s "$work/home/missing.png" "$work/home/idle.png" || exit 1
  echo "Widget and shared controller passed on $theme."
done
