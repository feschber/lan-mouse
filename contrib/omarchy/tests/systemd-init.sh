#!/bin/bash
# Guest PID 1 only. Invoked by systemd-vm.sh in a RAM filesystem.
set -euo pipefail
[[ $$ -eq 1 && ${lanmousetest:-} == 1 && $0 == /init ]] || exit 1
export PATH=/usr/bin
mount -t proc proc /proc
grep -qw 'lanmousetest=1' /proc/cmdline
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mount -t cgroup2 cgroup2 /sys/fs/cgroup
mount -t tmpfs tmpfs /run
trap 'systemctl --force --force poweroff' EXIT
mkdir -p /run/systemd/system /run/user/0/systemd /root/.config/{lan-mouse,systemd/user} /sys/fs/cgroup/fixture
echo $$ >/sys/fs/cgroup/fixture/cgroup.procs
chmod 700 /run/user/0
ip link set lo up
export HOME=/root XDG_RUNTIME_DIR=/run/user/0 LANG=C.UTF-8 LAN_MOUSE_LOG_LEVEL=warn
export SYSTEMD_UNIT_PATH=/root/.config/systemd/user:/usr/lib/systemd/user
export SYSTEMD_GENERATOR_PATH='' SYSTEMD_ENVIRONMENT_GENERATOR_PATH='' SYSTEMD_LOG_TARGET=console SYSTEMD_COLORS=0
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/0/bus
config=/root/.config/lan-mouse/config.toml
printf 'capture_backend = "dummy"\nemulation_backend = "dummy"\nport = 4242\n' > "$config"
/usr/lib/systemd/systemd --user --unit=fixture.target &
sleep 1
unit=lan-mouse.service
fail() {
  echo "VM FAILED at line $1"
  systemctl --user --no-pager status "$unit" || true
  exit 1
}
trap 'fail $LINENO' ERR

# Read changes from the same pipe as the bar. Transient states can coalesce.
coproc watch { lan-mouse-control watch; }
expect() {
  local line
  while IFS= read -r -t 9 line <&"${watch[0]}"; do
    printf 'Observed %s\n' "$line"
    if [[ $line == "{\"state\":\"$1\",\"error\":null}" ]]; then return 0; fi
    [[ $line == *'"error":null'* ]] || return 1
  done
  echo "Missing expected state $1"
  return 1
}
toggle() { echo toggle >&"${watch[1]}"; }
expect off
for pass in {1..4}; do
  toggle
  expect starting
  expect idle
  [[ $(systemctl --user show -p MainPID --value "$unit") -gt 1 ]]
  if [[ $pass == 1 ]]; then sha256sum /root/.config/lan-mouse/* > /tmp/identity; fi
  toggle
  expect stopping
  expect off
  [[ ! -e $XDG_RUNTIME_DIR/lan-mouse-socket.sock ]]
  sha256sum -c /tmp/identity
done
[[ $(systemctl --user is-enabled "$unit") == disabled ]]
echo '== Repeated toggles, identity and disabled login PASSED =='

systemctl --user start "$unit"
expect idle
systemctl --user stop "$unit"
expect off
lan-mouse daemon &
standalone=$!
expect external
toggle
expect external
[[ $(systemctl --user show -p MainPID --value "$unit") == 0 ]]
kill -INT "$standalone"
wait "$standalone"
expect off
echo '== External changes and standalone daemon PASSED =='

for _ in {1..25}; do
  mv "/usr/lib/systemd/user/$unit" /tmp/saved.service
  systemctl --user daemon-reload
  expect missing
  toggle
  expect missing
  ln -s /dev/null "/usr/lib/systemd/user/$unit"
  systemctl --user daemon-reload
  expect masked
  mv -f /tmp/saved.service "/usr/lib/systemd/user/$unit"
  systemctl --user daemon-reload
  expect off
done
echo '== Missing, masked and restored unit PASSED =='
systemctl --user enable "$unit"
toggle
expect idle
toggle
expect off
[[ $(systemctl --user is-enabled "$unit") == enabled ]]
echo '== Enabled login remains enabled PASSED =='

# A bad command must stay stoppable while systemd waits to restart it.
cat > "/root/.config/systemd/user/$unit" <<'UNIT'
[Service]
Type=notify
ExecStart=/usr/bin/lan-mouse --invalid-fixture-argument
Restart=on-failure
RestartSec=15
UNIT
systemctl --user daemon-reload
if systemctl --user start "$unit"; then fail "$LINENO"; fi
expect retrying
toggle
expect stopping
expect off
echo '== Stop automatic retries after a failed start PASSED =='

# A user-local unit should retain its own command and still receive the drop-in.
cat > "/root/.config/systemd/user/$unit" <<'UNIT'
[Service]
ExecStart=/usr/bin/lan-mouse --capture-backend dummy --emulation-backend dummy daemon
[Install]
WantedBy=graphical-session.target
UNIT
systemctl --user daemon-reload
[[ $(systemctl --user show -p NotifyAccess --value "$unit") == main ]]
[[ $(systemctl --user show -p KillSignal --value "$unit") == 2 ]]
[[ $(systemctl --user show -p Type --value "$unit") == simple ]]
toggle
expect idle
toggle
expect off
echo '== User-local unit and package drop-in PASSED =='

# Generate a fresh identity on the guest's second loopback-only endpoint.
mkdir -p /tmp/peer/lan-mouse /run/peer
peer_config=/tmp/peer/lan-mouse/config.toml
printf 'port = 4243\ncapture_backend = "dummy"\nemulation_backend = "dummy"\n' > "$peer_config"
start_peer() {
  XDG_CONFIG_HOME=/tmp/peer XDG_RUNTIME_DIR=/run/peer lan-mouse daemon >/tmp/peer.log 2>&1 &
  sender=$!
}
start_peer
sleep 0.25
kill -INT "$sender"
wait "$sender"
fingerprint=$(sed -n '/^-----BEGIN CERTIFICATE-----/,/^-----END CERTIFICATE-----/p' /tmp/peer/lan-mouse/lan-mouse.pem |
  grep -v '^---' | base64 -di | sha256sum | cut -c1-64 | sed 's/../&:/g;s/:$//')
[[ ${#fingerprint} == 95 ]]
cp "$config" /tmp/orig-config
printf '\n[authorized_fingerprints]\n"%s" = "local fixture"\n' "$fingerprint" >> "$config"
printf '\n[[clients]]\nposition = "left"\nips = ["127.0.0.1"]\nactivate_on_startup = true\n' >> "$peer_config"
toggle
expect idle
start_peer
expect connected
[[ $(lan-mouse-control status) == '{"state":"connected","error":null}' ]]
kill -KILL "$sender"
wait "$sender" || true
expect idle
toggle
expect off
cp /tmp/orig-config "$config"
sha256sum -c /tmp/identity
echo '== Peer presence, late subscriber and abrupt disconnect PASSED =='
echo '== VM PASSED =='
