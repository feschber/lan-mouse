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
timeout 35 bwrap --die-with-parent --unshare-all --new-session \
  --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib /lib64 \
  --dev /dev --proc /proc --tmpfs /tmp --dir /run/fixture \
  --ro-bind "$daemon" /fixture/lan-mouse --ro-bind "$test_bin" /fixture/test \
  --clearenv --setenv HOME /tmp --setenv XDG_RUNTIME_DIR /run/fixture \
  --setenv NOTIFY_SOCKET /tmp/outgoing --setenv RUST_BACKTRACE 1 \
  /fixture/test --ignored --exact systemd::peers::authenticated_loopback --nocapture
