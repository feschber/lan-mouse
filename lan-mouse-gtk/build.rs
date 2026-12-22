fn main() {
    // `cfg!(unix)` / `cfg!(target_os)` describe the host the build script runs on,
    // not the compilation target, so read Cargo's target cfg env vars instead.
    let unix =
        std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "unix"));
    let macos = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    let wayland_window_id = cfg!(feature = "wayland_window_id");
    let wayland_window_id = unix && !macos && wayland_window_id;
    println!("cargo::rustc-check-cfg=cfg(wayland_window_id)");

    if wayland_window_id {
        println!("cargo::rustc-cfg=wayland_window_id");
    }

    // composite_templates
    glib_build_tools::compile_resources(
        &["resources"],
        "resources/resources.gresource.xml",
        "lan-mouse.gresource",
    );
}
