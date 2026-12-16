# LAN Mouse for Omarchy verification

## Locked baseline on NZXT

On 2026-12-15 (Pacific), the `omarchy` kickoff commit
`a7204741cc17f793f701d9c533558c1375878e8c` differed from
[feschber/lan-mouse](https://github.com/feschber/lan-mouse/commit/4819d8796f7b7b7dcb92dc9085c32e0d867bf7bb)
only by the kickoff and prototype widget. Local `main` remains at
`4819d8796f7b7b7dcb92dc9085c32e0d867bf7bb`. The upstream manifest reports
0.11.0. Its tracked Cargo.lock had SHA-256
`99b9992684474d8adf545ec5aa8f6dc42849c455557b7311d04753a1c3e966a8`.

The build host ran x86_64 Omarchy 4.6.1, mise 2026.12.6, rustc 1.100.1
(`20ddd0171`), Cargo 1.100.1 (`3acc79c0c`) and GCC 16.2.1. Arch build
dependencies include base-devel, pkgconf, glib2, gtk4, libadwaita, libx11
and libxtst. The installed GTK and libadwaita versions were 4.24.2 and
1.10.0. Use the stable Rust toolchain with rustfmt and Clippy. Run commands
from the repository root.

```sh
mise exec rust@stable -- cargo build --locked --workspace -j 6
mise exec rust@stable -- cargo test --locked --workspace -j 6
mise exec rust@stable -- cargo fmt --all -- --check
mise exec rust@stable -- cargo clippy --locked --workspace --all-targets --all-features -j 6
```

All four commands passed. The upstream test run executed zero tests on
Linux. Cargo warned about unused dependencies `x11` in input-capture and
`thiserror` in input-event. These warnings predate the fork changes.

## First Omarchy release

These checks ran on NZXT on 2026-12-16 UTC. The fork adds direct
references to already-locked zbus 5.14.0 and test-only tempfile 3.27.0.
No dependency versions changed. The release Cargo.lock SHA-256 is
`f607c199191a2030f4204087610f03548dbf51c65ef68f8ae80d57b36c76f144`.

### Rust and control

```sh
mise exec rust@stable -- cargo build --locked --workspace --all-features -j 6
mise exec rust@stable -- cargo test --locked --workspace --all-features -j 6
mise exec rust@stable -- cargo fmt --all -- --check
mise exec rust@stable -- cargo clippy --locked --workspace --all-targets --all-features -j 6 -- -D warnings
mise exec rust@stable -- cargo check --locked --no-default-features --features omarchy --bins
```

The default workspace build and tests, feature build, rustfmt and Clippy
passed. The two baseline Cargo manifest warnings remain. The headless check
also passed with an unused upstream GTK launcher warning. Six all-feature
tests passed. Two additional network tests require a private namespace
and ran separately through `peers.sh` below.

- A private dbus-daemon and a fixture manager exercised the actual control
  binary. Cases include missing, masked and unloaded units, external state
  changes, duplicate clicks, failed jobs, denied actions, automatic restart
  cancellation, independent daemon ownership, stale sockets, EOF and bus loss.
- The dummy input test verified per-handle held-key cleanup on destroy and
  terminate. A separate notification test exercised Linux abstract sockets.
- The network tests use fresh credentials, dummy backends, an isolated
  filesystem and only loopback. They passed rejection of an unapproved
  certificate, two authorized connections, first and last peer notifications,
  abrupt peer loss and graceful daemon shutdown.

### Widget and layout

Tested with Omarchy 4.6.1-1, Quickshell 0.3.2.r7.g2b4501a-15, Bash 5.3,
jq 1.8.2, coreutils 9.12 and GNU tar 1.35. Run the following from the
checkout. The test previews use a private home, bus and offscreen Qt backend.

```sh
omarchy plugin validate contrib/omarchy/jackmhny.lan-mouse
contrib/omarchy/tests/widget-setup.sh
contrib/omarchy/tests/widget.sh contrib/omarchy/jackmhny.lan-mouse target/widget-preview
shellcheck -x contrib/omarchy/arch/build.sh contrib/omarchy/lan-mouse-widget contrib/omarchy/tests/*.sh
```

Manifest validation, layout tests, two-theme rendering and ShellCheck
0.12.0 passed. Omarchy’s plugin preview also rendered the 21 × 26 widget
offscreen on NZXT. The automated Quickshell test mounts two widgets on
Gruvbox and Catppuccin Latte. It checks one shared helper, left-click
locking, tooltip text, the warning glyph, malformed data, manual recovery
and process cleanup. It saves distinct off, idle, connected and missing
service images for each theme.

Layout fixtures passed both anchor and clock fallback placement, duplicate
removal, installation from defaults, idempotent updates, downgrade, rollback
after a failed write, and removal. Malformed, linked and locally edited
files were preserved. The stock indicator group and other layout entries
were unchanged.

### Package and compatibility

Use a local, trusted stock package for the mixed-version and rollback tests.
The example uses the cached Arch build with the XPS revision. The tests
also support a fork-only run by omitting the stock arguments. The VM test
requires x86_64 KVM access, qemu-system-x86_64, bsdtar, zstd, iproute2,
systemd and an installed kernel image. Set `KERNEL` if the image is not at
`/usr/lib/modules/$(uname -r)/vmlinuz`. The loopback tests need bubblewrap.

```sh
contrib/omarchy/arch/build.sh
out="target/arch/$(git rev-parse HEAD)"
pkg="$out/lan-mouse-omarchy-0.11.0.omarchy1-1-x86_64.pkg.tar.zst"
stock=/var/cache/pacman/pkg/lan-mouse-0.11.0-2-x86_64.pkg.tar.zst
contrib/omarchy/tests/package.sh "$pkg" "$stock"
contrib/omarchy/tests/systemd-vm.sh "$pkg"
mkdir -p "$out/stock" "$out/fork"
bsdtar -xf "$stock" -C "$out/stock" usr/bin/lan-mouse
bsdtar -xf "$pkg" -C "$out/fork" usr/bin/lan-mouse usr/share/lan-mouse-omarchy
contrib/omarchy/tests/peers.sh "$out/fork/usr/bin/lan-mouse" "$out/stock/usr/bin/lan-mouse"
contrib/omarchy/tests/widget.sh "$out/fork/usr/share/lan-mouse-omarchy/jackmhny.lan-mouse" "$out/preview"
cp "$pkg" "$out/first-build.zst"
contrib/omarchy/arch/build.sh "$(git rev-parse HEAD)"
cmp "$out/first-build.zst" "$pkg"
```

| Check | Observed result |
| --- | --- |
| Rebuild | Two clean builds of the same commit on NZXT matched byte for byte. The builder writes a SHA-256 sidecar for each archive. |
| Staging | Pacman in a throwaway root installed stock, swapped to the fork, rolled back to stock, reinstalled the fork and removed it. No package files were missing. Fixture config, certificate and user unit checksums survived. Dependencies were checked by makepkg on the host and skipped in the empty staging database. |
| Real systemd 262.2 | A diskless QEMU guest ran the user manager, a private D-Bus and the daemon. Repeated toggles kept disabled and enabled login states intact. The local unit retained its command. External changes, missing and masked units, cancellation of automatic retries, an unmanaged daemon, a late subscriber and abrupt peer loss all passed. |
| Reload stress | A broad signal subscription timed out during testing. Filtering manager signals to the unit passed 100 missing, masked and restored cycles across two runs. The committed VM test repeats 25 cycles. |
| Arch 0.11.0-2 (`0d2190e7`) | Before the greeting change, the old listener disconnected on event 11. Dummy motion then reached the receiving backend from fork to stock, stock to fork and fork to fork. No packet encoding or trust checks changed. |

### Remaining two-host checks

These require an intentional session with both physical machines. No live
service, bar or login setting was replaced during this verification.

1. On NZXT and XPS, check the original fingerprints and authorized peers.
   Keep each machine’s own certificate. Verify the user unit and prior login
   preference on each host.
2. Verify real capture consent and edge handoff both ways. The expected
   starting point is layer-shell capture on NZXT and input-capture-portal
   on XPS, with wlroots emulation on both. Check the clock-side placement,
   hover text, stop/start and external changes on the actual bars.
3. Check pointer motion, scrolling, keyboard modifiers and the configured
   release chord. Disconnect a peer and verify key release, dot removal,
   reconnection and unchanged trust. Check login/logout and resume with
   the original startup preferences.
