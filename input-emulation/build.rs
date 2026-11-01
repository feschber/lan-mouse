fn main() {
    // `cfg!(unix)` / `cfg!(target_os)` describe the host the build script runs on,
    // not the compilation target, so read Cargo's target cfg env vars instead.
    let unix =
        std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "unix"));
    let macos = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    let libei = cfg!(feature = "libei");
    let x11 = cfg!(feature = "x11");
    let wlroots = cfg!(feature = "wlroots");
    let rdp = cfg!(feature = "remote_desktop_portal");
    let wayland_window_id = cfg!(feature = "wayland_window_id");

    let libei = unix && !macos && libei;
    let wlroots = unix && !macos && wlroots;
    let x11 = unix && !macos && x11;
    let rdp = unix && !macos && rdp;
    let wayland_window_id = unix && !macos && wayland_window_id;

    println!("cargo::rustc-check-cfg=cfg(wlroots)");
    println!("cargo::rustc-check-cfg=cfg(libei)");
    println!("cargo::rustc-check-cfg=cfg(x11)");
    println!("cargo::rustc-check-cfg=cfg(rdp)");
    println!("cargo::rustc-check-cfg=cfg(wayland_window_id)");

    if libei {
        println!("cargo::rustc-cfg=libei");
    }
    if x11 {
        println!("cargo::rustc-cfg=x11");
    }
    if wlroots {
        println!("cargo::rustc-cfg=wlroots");
    }
    if rdp {
        println!("cargo::rustc-cfg=rdp");
    }
    if wayland_window_id {
        println!("cargo::rustc-cfg=wayland_window_id");
    }
}
