# LAN Mouse for Omarchy

Build a separately packaged, user-controlled keyboard and mouse sharing tool for Jack’s Omarchy machines. Work on NZXT independently of XPS power or connectivity. The fork retains upstream history, license and attribution. Keep upstream main available for comparison.

## First working release

1. Establish a locked Rust build and baseline tests on NZXT. Record the upstream revision, dependencies and reproducible commands. Use mise exec rust@stable. XPS currently runs 0.11.0 (0d2190e7) with input-capture-portal and wlroots emulation.
2. Upstream is already Rust. Rewrite the service control and state reporting in Rust first, replacing the prototype Python watcher. Keep the existing protocol, trust checks, peer identity, configuration and input backends compatible. Document the boundary and a staged plan for further rewrites.
3. Ship the optional Quickshell plugin under contrib/omarchy as a standalone community widget. Place it in centerEnd immediately after crmne.hyprmoncfg, with a right-of-clock fallback. Reserve the left indicator group for system packages. Leave Omarchy sources and stock indicators untouched.
4. Left click starts or stops the user service without changing login enablement. Show live external changes, a dim off icon, clear failure feedback and useful hover text. Distinguish daemon availability from a connected peer. Avoid polling and duplicate processes.
5. Provide a reproducible Arch package, user unit, opt-in plugin setup, upgrade and rollback instructions. Preserve existing credentials and configuration. Test install and removal in staging, including a missing service and repeated toggles.

## Acceptance

Build and test the Rust code, validate and render the widget, and exercise service transitions with isolated fixtures. Commit focused changes locally on omarchy. Record commands, outcomes and remaining two-host checks. Do not move the cursor, inject input into a live session, replace running services, publish releases or depend on the XPS being online.
