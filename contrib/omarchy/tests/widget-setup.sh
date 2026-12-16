#!/usr/bin/env bash
set -euo pipefail

root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
export HOME="$root/test user" OMARCHY_PATH="$root/omarchy"
export XDG_CONFIG_HOME="$HOME/.config"
dir=$XDG_CONFIG_HOME/omarchy
config=$dir/shell.json
defaults=$OMARCHY_PATH/config/omarchy/shell.json
id=jackmhny.lan-mouse
plugin=$dir/plugins/$id
setup=$(dirname -- "${BASH_SOURCE[0]}")/../lan-mouse-widget
src=$root/package/$id
new=$root/upgrade/$id

reject() {
  if "$@" >"$root/log" 2>&1; then
    printf 'Unexpected success: %s\n' "$*" >&2
    exit 1
  fi
}

same_json() {
  jq -es 'length == 2 and .[0] == .[1]' "$1" "$2" >/dev/null
}

mkdir -p -- "${defaults%/*}" "${src%/*}" "${new%/*}"
cp -R -- "${setup%/*}/$id" "$src"
cp -R -- "$src" "$new"
printf '\n// Upgrade fixture\n' >> "$new/BarWidget.qml"
printf '{}\n' > "$new/i18n/extra.json"
cat > "$defaults" <<'EOF'
{
  "version": 1, "idle": {"lock": 300}, "plugins": [{"id":"user.panel"}],
  "bar": {"position":"bottom", "layout": {
    "left": [{"id":"omarchy.menu"}],
    "centerBegin": [{"id":"omarchy.indicators","options":{"enabled":true}}],
    "center": [{"id":"omarchy.clock","format":"HH:mm"}],
    "centerEnd": [{"id":"omarchy.elsewhen"}, "omarchy.weather"],
    "right": [{"id":"omarchy.tray"}], "tray": [], "custom": {"keep":true}
  }}
}
EOF
cp -- "$defaults" "$root/stock"

# No config yet. Install from isolated defaults and leave the originals alone.
"$setup" remove
reject "$setup"
reject "$setup" install --source
reject "$setup" remove --source "$src"
[[ ! -e $dir ]]
"$setup" install --source "$src"
cmp -- "$src/BarWidget.qml" "$plugin/BarWidget.qml"
cmp -- "$src/i18n/en.json" "$plugin/i18n/en.json"
jq -e --arg id "$id" '.bar.layout.centerEnd == [
  {id:$id}, {id:"omarchy.elsewhen"}, "omarchy.weather"]' "$config" >/dev/null
before=$(stat -c %i "$config" "$plugin")
"$setup" install --source "$src"
[[ $(stat -c %i "$config" "$plugin") == "$before" ]]
"$setup" install --source "$new"
"$setup" remove
"$setup" remove
[[ ! -e $plugin && ! -e $config ]]
"$setup" install --source "$src"
jq '.idle.lock = 600' "$config" > "$root/changed"
cp "$root/changed" "$config"
"$setup" remove
jq '.idle.lock = 600' "$defaults" > "$root/expected"
same_json "$config" "$root/expected"
cmp -- "$defaults" "$root/stock"

# Preserve unrelated entries, settings and user files, moving any old copies
# (including string IDs) to a single entry next to the monitor widget.
mkdir -p "$dir/plugins/omarchy.indicators" "$XDG_CONFIG_HOME/lan-mouse"
printf 'unchanged\n' > "$dir/plugins/omarchy.indicators/BarWidget.qml"
printf 'private\n' > "$XDG_CONFIG_HOME/lan-mouse/config.toml"
jq '.bar.layout.centerEnd[1:1] = [{"id":"crmne.hyprmoncfg","custom":true}]' \
  "$defaults" > "$root/custom"
jq --arg id "$id" '
  .bar.layout.centerBegin += [{id:$id, setting:42}]
  | .bar.layout.left += [$id] | .bar.layout.tray += [$id]
' "$root/custom" > "$config"
chmod 640 "$config"
"$setup" install --source "$src"
[[ $(stat -c %a "$config") == 640 ]]
jq -e --arg id "$id" '.bar.layout.centerEnd[2] == {id:$id, setting:42}' "$config" >/dev/null
jq 'del(.bar.layout.centerEnd[2])' "$config" > "$root/rest"
same_json "$root/custom" "$root/rest"

# Simulate a failed layout commit after swapping in a new tree.
mkdir "$root/fail"
cat > "$root/fail/mv" <<'EOF'
#!/usr/bin/env bash
if [[ $2 == --exchange && -f ${EDIT_DURING_SWAP:-} ]]; then
  /usr/bin/mv -- "$EDIT_DURING_SWAP" "$4/.edited"
fi
if [[ ${!#} == "$HOME/.config/omarchy/shell.json" ]]; then exit 1; fi
exec /usr/bin/mv "$@"
EOF
chmod +x "$root/fail/mv"
cp "$config" "$root/installed"
PATH="$root/fail:$PATH" reject "$setup" remove
cmp "$root/installed" "$config"
cmp "$src/BarWidget.qml" "$plugin/BarWidget.qml"
printf 'concurrent edit\n' > "$root/edit"
PATH="$root/fail:$PATH" EDIT_DURING_SWAP="$root/edit" reject "$setup" install --source "$new"
[[ $(<"$plugin/.edited") == 'concurrent edit' ]]
rm -- "$plugin/.edited"
cmp "$src/BarWidget.qml" "$plugin/BarWidget.qml"
cp "$root/custom" "$config"
PATH="$root/fail:$PATH" reject "$setup" install --source "$new"
cmp "$root/custom" "$config"
cmp "$src/BarWidget.qml" "$plugin/BarWidget.qml"

# Upgrade, downgrade, then remove after the user has edited another setting.
"$setup" install --source "$new"
cmp "$new/BarWidget.qml" "$plugin/BarWidget.qml"
[[ -f $plugin/i18n/extra.json ]]
"$setup" install --source "$src"
cmp "$src/BarWidget.qml" "$plugin/BarWidget.qml"
[[ ! -e $plugin/i18n/extra.json ]]
jq '.idle.lock = 100' "$config" > "$root/edited"
cp "$root/edited" "$config"
"$setup" remove
jq '.idle.lock = 100' "$root/custom" > "$root/expected"
same_json "$root/expected" "$config"
[[ ! -e $plugin ]]
[[ $(<"$dir/plugins/omarchy.indicators/BarWidget.qml") == unchanged ]]
[[ $(<"$XDG_CONFIG_HOME/lan-mouse/config.toml") == private ]]
PATH="$root/fail:$PATH" reject "$setup" install --source "$src"
[[ ! -e $plugin ]]
same_json "$root/expected" "$config"

# A string anchor is valid too. A missing centerEnd starts empty.
printf '{"version":1,"bar":{"layout":{"centerEnd":["crmne.hyprmoncfg","other"]}}}\n' > "$config"
"$setup" install --source "$src"
jq -e --arg id "$id" '.bar.layout.centerEnd == ["crmne.hyprmoncfg",{id:$id},"other"]' "$config" >/dev/null
printf '{"version":1,"bar":{"layout":{}}}\n' > "$config"
"$setup" install --source "$src"
jq -e --arg id "$id" '.bar.layout.centerEnd == [{id:$id}]' "$config" >/dev/null

# Local edits and untracked files must survive upgrades and removal.
cp "$config" "$root/installed"
printf 'local edit\n' > "$plugin/i18n/en.json"
reject "$setup" install --source "$new"
cmp "$config" "$root/installed"
[[ $(<"$plugin/i18n/en.json") == 'local edit' ]]
cp "$src/i18n/en.json" "$plugin/i18n/en.json"
touch "$plugin/.user-file"
reject "$setup" install --source "$new"
"$setup" remove 2>"$root/log"
[[ -e $plugin/.user-file && -s $root/log ]]
jq -e '.bar.layout.centerEnd == []' "$config" >/dev/null
mv "$plugin" "$root/kept"
mkdir "$plugin"
reject "$setup" install --source "$src"
"$setup" remove 2>"$root/log"
rmdir "$plugin"
ln -s "$src" "$plugin"
reject "$setup" install --source "$new"
"$setup" remove 2>"$root/log"
[[ -L $plugin ]]
unlink "$plugin"

# Bad inputs, linked config and unsupported schema versions fail closed.
ln -s "$defaults" "$new/link"
reject "$setup" install --source "$new"
unlink "$new/link"
printf '{"id":"someone.else"}\n' > "$new/manifest.json"
reject "$setup" install --source "$new"
[[ ! -e $plugin ]]
for invalid in '' 'bad json' '{} {}' '{"version":2,"bar":{"layout":{}}}' \
  '{"version":1,"bar":{"layout":{"centerEnd":{}}}}'; do
  printf '%s\n' "$invalid" > "$config"
  cp "$config" "$root/bad"
  reject "$setup" install --source "$src"
  reject "$setup" remove
  cmp "$root/bad" "$config"
  [[ ! -e $plugin ]]
done
ln -sf "$defaults" "$config"
reject "$setup" install --source "$src"
[[ -L $config && ! -e $plugin ]]
cmp "$root/stock" "$defaults"
[[ -z $(find "$dir" -maxdepth 1 -name '.lan-mouse-widget.*' -print -quit) ]]
printf 'Widget setup tests passed.\n'
