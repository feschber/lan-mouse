# LAN Mouse for Omarchy

This is Jack Mahoney’s fork of [Lan Mouse](https://github.com/feschber/lan-mouse),
licensed GPL-3.0-or-later. The first local Arch release is
`lan-mouse-omarchy 0.11.0.omarchy1-1`. The daemon, GTK app and CLI keep
their original names. The independent `jackmhny.lan-mouse` community
widget is optional.

## Build from the checkout

Use an x86_64 Arch environment with base-devel, git, mise, pkgconf, glib2,
gtk4, libadwaita, libx11, libxtst, hicolor-icon-theme, systemd, dbus and jq.
The helper uses Bash, GNU coreutils with `mv --exchange` and
`--update=none-fail`, GNU tar, diffutils, findutils and util-linux.
Use Omarchy with Quickshell for the bar. See [verification](VERIFICATION.md)
for tested versions, lint, isolated package tests and peer checks.

Run from the repository root as a regular user. Building does not install or
sign anything.

```sh
mise exec rust@stable -- rustc --version
contrib/omarchy/arch/build.sh
pkgdir="target/arch/$(git rev-parse HEAD)"
pacman -Qip "$pkgdir"/lan-mouse-omarchy-*.pkg.tar.zst
cat "$pkgdir"/*.pkg.tar.zst.sha256
```

The script packages the committed tree, including that commit’s own recipe.
Pass a full local commit as its optional argument to rebuild an older release.
It writes a pinned PKGBUILD under `target/arch/<commit>/`, uses Git’s commit
time as `SOURCE_DATE_EPOCH`, verifies the source archive SHA-256, fetches
Cargo.lock dependencies with `--locked` and builds and tests with `--frozen`.
It runs makepkg through `mise exec rust@stable`. Keep the same toolchain,
package set, build path and makepkg configuration for a byte comparison.
The installed `/usr/share/doc/lan-mouse-omarchy/REVISION` identifies the
source commit. The daemon’s eight-character build ID still comes from Git.

## Install or upgrade deliberately

The fork provides and conflicts with Arch’s `lan-mouse` because both ship
`/usr/bin/lan-mouse` and the same desktop entry. Pacman asks before the swap.
Keep the previous package archive available. Close any standalone GTK
instance and release remote control before stopping a running service.
Record its running and login states first.

```sh
systemctl --user is-active lan-mouse.service
systemctl --user is-enabled lan-mouse.service
systemctl --user cat lan-mouse.service
```

An absent or inactive unit is normal on a new setup. If it was running,
stop it with `systemctl --user stop lan-mouse.service` before installing.
The following commands assume the build above and a deliberate package swap.

```sh
sudo pacman -U "$pkgdir"/lan-mouse-omarchy-*.pkg.tar.zst
systemctl --user daemon-reload
lan-mouse-control status
```

Start it again only if it was previously running or you want it on now.
Use `systemctl --user start lan-mouse.service` or the widget. Login startup
is a separate choice. Neither the package nor the widget enables or disables
the service. On a fresh install the unit starts disabled.

The package writes only under `/usr`. Existing
`${XDG_CONFIG_HOME:-$HOME/.config}/lan-mouse/config.toml`,
`lan-mouse.pem`, custom certificate locations, authorized fingerprints and
peer settings stay in place. The daemon keeps upstream’s first-run behavior
of creating missing files. Never copy one machine’s private key onto another.

A user-local `~/.config/systemd/user/lan-mouse.service` takes precedence.
The packaged `10-omarchy.conf` drop-in sets `NotifyAccess=main` and
`KillSignal=SIGINT` so direct daemon commands keep their backend flags,
report peers and run key-release cleanup. It also applies to user-local
units. Review any custom wrapper or later drop-in with `systemctl --user cat`.
The packaged unit uses `Type=notify`. A custom command that runs a different
binary can report unknown peer status.

## Opt into the widget

Run this as your desktop user after installation or upgrade.

```sh
lan-mouse-widget install
```

The helper places one copy immediately after `crmne.hyprmoncfg` in
`bar.layout.centerEnd`, or first
in that section beside the clock if the anchor is absent. It preserves
other entries, including the stock indicators in `centerBegin`. Omarchy
hot-reloads its own shell.json and user plugins. No edits to the stock
shell, built-in plugins or indicators are needed.

The helper copies files into `~/.config/omarchy/plugins/jackmhny.lan-mouse`.
It stages changes, checks for local edits and rejects links in the plugin
tree or a linked shell.json or plugins directory. If you have the earlier
Python prototype or an edited plugin, move its folder to a backup outside
the plugins directory before installing. Keep a copy of shell.json if you
want to restore the exact previous layout. Removal keeps modified and
unmanaged folders. A shell.json created from defaults is removed only if
unchanged. Existing layouts may be reformatted by jq.

| Appearance | Meaning and left-click behavior |
| --- | --- |
| Dim mouse | Off. Click to start. Changes in progress temporarily lock the button. |
| Bright mouse | Running. Hover distinguishes ready with no peers, unknown peer status and a standalone daemon. Click to stop a managed unit. |
| Mouse with an accent dot | At least one peer is connected. Click to stop the service. |
| Warning triangle | Hover for the failed action or missing, masked or unavailable unit. Click to retry, recheck, or stop automatic retries as shown. |

A connected peer does not guarantee that the compositor has granted input
permissions. A standalone daemon belongs to the GTK app or its launcher.
Close it there to use the switch. The widget never kills an unrelated
process. If the helper or session bus disappears, the widget shows a
warning and retries on click. Inspect service failures with
`journalctl --user -u lan-mouse.service -b`.

## Roll back

1. Run `lan-mouse-widget remove` before removing the fork. Stop a running
   unit and close GTK while no input is being shared.
2. Use `sudo pacman -U /path/to/previous.pkg.tar.zst` for a saved package,
   or `sudo pacman -S lan-mouse` for Arch’s current build. To uninstall
   without replacement use `sudo pacman -R lan-mouse-omarchy`.
3. Run `systemctl --user daemon-reload`. The fork’s unit and drop-in leave
   with the package. Arch 0.11.0-2 supplies no user unit. Keep a pre-existing
   user-local unit, or restore the saved one if needed. Check the recorded
   login state and start only a previously running service. A login symlink
   created explicitly for the vendor unit should be disabled before removing
   that unit if you no longer want automatic startup.
4. For an earlier fork package, reinstall its widget copy with
   `lan-mouse-widget install` if desired. To restore the prototype, return
   its saved folder and original layout. Keep the LAN Mouse configuration
   and certificate in place throughout.

## Rust boundary and follow-up

The Linux-only `omarchy` feature adds a systemd readiness and peer-presence
reporter and `lan-mouse-control`. The daemon sends only `READY=1` and
the fixed `STATUS` values `lan_mouse::systemd::{IDLE, CONNECTED}` to systemd.
An outgoing DTLS receive loop and each authenticated
incoming peer’s existing liveness window hold connection guards. Only the
first arrival and last departure change the status. Incoming disconnects
can take one existing watchdog cycle to appear.

`lan-mouse-control status` prints one JSON snapshot. `lan-mouse-control watch`
prints newline-delimited snapshots, accepts `toggle` lines on stdin and
exits at EOF. For example, `{"state":"idle","error":null}` means ready
with no peers. Failed actions set `error` to `start` or `stop`. Quickshell
shares one process per shell across displays. The controller subscribes to
user-manager signals before querying state, tracks the returned job path,
and checks the existing Unix socket when the service is down. Filesystem
events detect standalone launches. No periodic service queries run.

The wire encoding, trust checks, certificate identities, client configuration
and OS input backends remain upstream. The Omarchy build lets the listener
send the existing `Hello` first. The stock 0.11.0 listener disconnects on
that unknown message, while its connector ignores unknown replies. Two fork
peers still exchange their builds. An outgoing connection to an upstream
build waiting for the same greeting may show no version. Authentication
continues unchanged. Builds without the feature keep upstream
greeting order.

Further work should proceed in stages. First verify the actual two-host
matrix in [VERIFICATION.md](VERIFICATION.md). Then isolate the daemon
lifecycle from the desktop frontends behind the tested Rust interface.
Consider protocol or backend changes separately, with compatibility tests
and explicit protocol versioning for any encoding change.
