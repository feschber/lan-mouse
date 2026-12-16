#!/usr/bin/env bash
# Exercise the real peer path with fresh certificates and only loopback.
set -euo pipefail
if (( $# == 0 )); then
  mise exec rust@stable -- cargo build --locked --features omarchy --bin lan-mouse
fi
daemon=$(realpath -e -- "${1:-target/debug/lan-mouse}")
test_bin=$(mise exec rust@stable -- cargo test --locked -p lan-mouse --lib --features omarchy \
  --no-run --message-format=json-render-diagnostics |
  jq -r 'select(.target.name=="lan_mouse" and .executable != null) | .executable')
[[ -x $test_bin && -x $daemon ]]
run_peer_test() {
  grep -Fxq "systemd::peers::$2: test" <<< "$("$test_bin" --list)"
  timeout 35 bwrap --die-with-parent --unshare-all --new-session \
    --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib /lib64 \
    --dev /dev --proc /proc --tmpfs /tmp --dir /run/fixture --dir /run/sender \
    --ro-bind-data 3 /etc/resolv.conf \
    --ro-bind "$1" /fixture/lan-mouse --ro-bind "${3:-$daemon}" /fixture/sender \
    --ro-bind "$test_bin" /fixture/test --clearenv --setenv HOME /tmp \
    --setenv XDG_RUNTIME_DIR /run/fixture --setenv NOTIFY_SOCKET /tmp/outgoing \
    /fixture/test --ignored --exact "systemd::peers::$2" --nocapture 3<<<"nameserver 127.0.0.1"
}
if (( $# > 1 )); then
  stock=$(realpath -e -- "$2")
  echo 'Testing fork sender and stock receiver'
  run_peer_test "$stock" paired_daemons
  echo 'Testing stock sender and fork receiver'
  run_peer_test "$daemon" paired_daemons "$stock"
fi
echo 'Testing two fork daemons'
run_peer_test "$daemon" paired_daemons
run_peer_test "$daemon" authenticated_loopback
