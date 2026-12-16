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
