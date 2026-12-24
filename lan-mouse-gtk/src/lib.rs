mod authorization_window;
mod client_object;
mod client_row;
mod fingerprint_window;
mod key_object;
mod key_row;
#[cfg(target_os = "macos")]
mod macos_privacy;
#[cfg(target_os = "macos")]
mod macos_status_item;
mod window;

use std::{env, process, str, sync::OnceLock};

use gtk::CssProvider;
use window::Window;

/// Local build's commit hash, set once by [`run`] before the GTK
/// main loop starts. Read by per-row UI to compare against each
/// peer's [`lan_mouse_ipc::ClientState::peer_commit`] for the
/// soft-warn version-mismatch indicator.
pub(crate) static LOCAL_COMMIT: OnceLock<[u8; 8]> = OnceLock::new();

/// Convenience: returns the local commit as an 8-char ASCII string,
/// or a placeholder if unset (which would indicate a programmer
/// error since [`run`] always sets it).
pub(crate) fn local_commit_str() -> String {
    LOCAL_COMMIT
        .get()
        .and_then(|c| std::str::from_utf8(c).ok())
        .unwrap_or("????????")
        .to_string()
}

#[cfg(wayland_window_id)]
use lan_mouse_ipc::WindowIdentifier;
use lan_mouse_ipc::{FrontendEvent, FrontendRequest};

use adw::Application;
use gtk::{IconTheme, gdk::Display, glib::clone, prelude::*};
use gtk::{gio, glib, prelude::ApplicationExt};

use self::client_object::ClientObject;
use self::key_object::KeyObject;

#[cfg(wayland_window_id)]
use gdk4_wayland::WaylandToplevel;
#[cfg(wayland_window_id)]
use std::{cell::RefCell, rc::Rc};

use thiserror::Error;

#[derive(Error, Debug)]
pub enum GtkError {
    #[error("gtk frontend exited with non zero exit code: {0}")]
    NonZeroExitCode(i32),
}

/// runs the gtk frontend.
/// `service_spawned` indicates that the caller just spawned the service,
/// which might not be listening yet.
pub fn run(local_commit: [u8; 8], service_spawned: bool) -> Result<(), GtkError> {
    log::debug!("running gtk frontend");
    LOCAL_COMMIT
        .set(local_commit)
        .expect("local_commit set once");

    #[cfg(windows)]
    let ret = {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024) // https://gitlab.gnome.org/GNOME/gtk/-/commit/52dbb3f372b2c3ea339e879689c1de535ba2c2c3 -> caused crash on windows
            .name("gtk".into())
            .spawn(move || {
                let _ = tx.send(gtk_main(service_spawned));
                // Must not return: GDK would destroy its OpenGL context while the
                // thread exits, which deadlocks in some graphics drivers.
                loop {
                    std::thread::park();
                }
            })
            .unwrap();
        rx.recv().expect("gtk thread panicked")
    };
    #[cfg(not(windows))]
    let ret = gtk_main(service_spawned);

    match ret {
        glib::ExitCode::SUCCESS => Ok(()),
        e => Err(GtkError::NonZeroExitCode(e.value())),
    }
}

fn gtk_main(service_spawned: bool) -> glib::ExitCode {
    #[cfg(target_os = "macos")]
    {
        configure_macos_bundle_environment();
        install_macos_gtk_log_filter();
    }

    #[cfg(windows)]
    forward_glib_logs();

    gio::resources_register_include!("lan-mouse.gresource").expect("Failed to register resources.");

    let app = Application::builder()
        .application_id("de.feschber.LanMouse")
        .build();

    app.connect_startup(|app| {
        load_css();
        load_icons();
        setup_actions(app);
        setup_menu(app);
    });
    app.connect_activate(move |app| build_ui(app, service_spawned));

    let args: Vec<&'static str> = vec![];
    app.run_with_args(&args)
}

/// GLib writes to the stderr of the C runtime, which does not exist in an
/// application without a console.
#[cfg(windows)]
fn forward_glib_logs() {
    glib::log_set_writer_func(|level, fields| {
        let field = |key| {
            fields
                .iter()
                .find(|f| f.key() == key)
                .and_then(|f| f.value_str())
        };
        let level = match level {
            glib::LogLevel::Error | glib::LogLevel::Critical => log::Level::Error,
            glib::LogLevel::Warning => log::Level::Warn,
            glib::LogLevel::Message => log::Level::Info,
            // GLib hides these by default
            glib::LogLevel::Info | glib::LogLevel::Debug => log::Level::Trace,
        };
        let domain = field("GLIB_DOMAIN").unwrap_or("GLib");
        log::log!(target: domain, level, "{}", field("MESSAGE").unwrap_or_default());
        glib::LogWriterOutput::Handled
    });
}

#[cfg(target_os = "macos")]
fn install_macos_gtk_log_filter() {
    glib::log_set_writer_func(|level, fields| {
        if level == glib::LogLevel::Warning && is_gtk_theme_parser_warning(fields) {
            return glib::LogWriterOutput::Handled;
        }

        glib::log_writer_default(level, fields)
    });
}

#[cfg(target_os = "macos")]
fn is_gtk_theme_parser_warning(fields: &[glib::LogField<'_>]) -> bool {
    let mut domain = None;
    let mut message = None;

    for field in fields {
        match field.key() {
            "GLIB_DOMAIN" => domain = field.value_str(),
            "MESSAGE" => message = field.value_str(),
            _ => {}
        }
    }

    domain == Some("Gtk")
        && message.is_some_and(|message| message.starts_with("Theme parser warning: gtk.css:"))
}

#[cfg(target_os = "macos")]
fn configure_macos_bundle_environment() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let Some(contents) = exe
        .parent()
        .and_then(|dir| dir.parent())
        .map(std::path::Path::to_owned)
    else {
        return;
    };

    let share = contents.join("Resources").join("share");
    if !share.exists() {
        return;
    }

    let schemas = share.join("glib-2.0").join("schemas");
    if schemas.exists() {
        env::set_var("GSETTINGS_SCHEMA_DIR", schemas);
    }

    env::set_var("XDG_DATA_DIRS", &share);
    env::set_var(
        "GTK_DATA_PREFIX",
        contents.join("Resources").to_string_lossy().as_ref(),
    );
}

fn load_css() {
    let provider = CssProvider::default();
    provider.load_from_resource("de/feschber/LanMouse/style.css");
    gtk::style_context_add_provider_for_display(
        &Display::default().expect("Could not connect to a display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn load_icons() {
    let display = &Display::default().expect("Could not connect to a display.");
    let icon_theme = IconTheme::for_display(display);
    icon_theme.add_resource_path("/de/feschber/LanMouse/icons");
}

// Add application actions
fn setup_actions(app: &adw::Application) {
    // Quit action
    // This is important on macOS, where users expect a File->Quit action with a Cmd+Q shortcut.
    let quit_action = gio::SimpleAction::new("quit", None);
    quit_action.connect_activate({
        let app = app.clone();
        move |_, _| {
            app.quit();
        }
    });
    app.add_action(&quit_action);
}

// Set up a global menu
//
// Currently this is used only on macOS
fn setup_menu(app: &adw::Application) {
    let menu = gio::Menu::new();

    let file_menu = gio::Menu::new();
    file_menu.append(Some("Quit"), Some("app.quit"));
    menu.append_submenu(Some("_File"), &file_menu);

    app.set_menubar(Some(&menu))
}

/// Whether the service's tray icon is shown right now: an item with the id
/// "lan-mouse" is registered with the tray host
/// (`org.kde.StatusNotifierWatcher`). Only then can the tray bring a hidden
/// window back, so the window is only hidden in that case. Checked each time,
/// because the service may have been started without a tray (an older build,
/// `LAN_MOUSE_NO_TRAY`) or registers its icon after the window opened.
#[cfg(all(unix, not(target_os = "macos")))]
fn lan_mouse_tray_shown() -> bool {
    if env::var_os("LAN_MOUSE_NO_TRAY").is_some() {
        return false;
    }
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return false;
    };
    let property = |service: &str, path: &str, interface: &str, name: &str| {
        bus.call_sync(
            Some(service),
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(interface, name).to_variant()),
            glib::VariantTy::new("(v)").ok(),
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|reply| reply.child_value(0).as_variant())
    };
    let Some(items) = property(
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
        "RegisteredStatusNotifierItems",
    )
    .and_then(|items| items.get::<Vec<String>>()) else {
        return false;
    };
    // entries are "service/object/path"; the service registers under its
    // well-known name "org.kde.StatusNotifierItem-<pid>-<n>"
    items
        .iter()
        .filter_map(|item| item.split_once('/'))
        .filter(|(service, _)| service.starts_with("org.kde.StatusNotifierItem-"))
        .any(|(service, path)| {
            property(
                service,
                &format!("/{path}"),
                "org.kde.StatusNotifierItem",
                "Id",
            )
            .and_then(|id| id.get::<String>())
            .is_some_and(|id| id == "lan-mouse")
        })
}

fn build_ui(app: &Application, service_spawned: bool) {
    // If a window already exists (re-activation), just present it
    if let Some(window) = app.windows().first() {
        window.present();
        return;
    }

    log::debug!("connecting to lan-mouse-socket");
    let conn = if service_spawned {
        // the service was just spawned and may not be listening yet:
        // wait for it instead of racing it with a second instance
        lan_mouse_ipc::connect()
    } else {
        lan_mouse_ipc::try_connect().or_else(|e| {
            log::warn!("could not connect to daemon ({e}), spawning a new one");
            if let Err(spawn_err) = process::Command::new(
                env::current_exe().expect("could not determine executable path"),
            )
            .args(env::args().skip(1))
            .arg("--wait-for-window")
            .arg("daemon")
            .spawn()
            {
                log::error!("failed to spawn daemon: {spawn_err}");
                process::exit(1);
            }
            lan_mouse_ipc::connect()
        })
    };
    let (mut frontend_rx, frontend_tx) = match conn {
        Ok(conn) => conn,
        Err(e) => {
            log::error!("{e}");
            process::exit(1);
        }
    };
    log::debug!("connected to lan-mouse-socket");

    let (sender, receiver) = async_channel::bounded(10);

    gio::spawn_blocking(move || {
        while let Some(e) = frontend_rx.next_event() {
            match e {
                Ok(e) => sender.send_blocking(e).unwrap(),
                Err(e) => {
                    log::error!("{e}");
                    break;
                }
            }
        }
    });

    let window = Window::new(app, frontend_tx);
    // while the service's tray icon is shown, closing the window only hides
    // it; the tray icon brings it back and quits
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        window.connect_close_request(|window| {
            if lan_mouse_tray_shown() {
                window.set_visible(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        // minimizing hides it too where the window system reports it (X11;
        // Wayland does not tell clients they were minimized)
        window.connect_realize(|window| {
            use gtk::gdk::prelude::ToplevelExt;
            let Some(toplevel) = window
                .surface()
                .and_then(|surface| surface.dynamic_cast::<gtk::gdk::Toplevel>().ok())
            else {
                return;
            };
            let window = window.downgrade();
            toplevel.connect_state_notify(move |toplevel| {
                if toplevel
                    .state()
                    .contains(gtk::gdk::ToplevelState::MINIMIZED)
                {
                    // hiding reports "minimized" on X11 too, hence the
                    // visibility check
                    if let Some(window) = window.upgrade() {
                        if window.is_visible() && lan_mouse_tray_shown() {
                            window.set_visible(false);
                        }
                    }
                }
            });
        });
    }
    #[cfg(target_os = "macos")]
    {
        window.connect_close_request(|window| {
            window.set_visible(false);
            glib::Propagation::Stop
        });
        macos_status_item::setup(app, &window);
        // First-launch TCC prompts. No-op when already granted.
        macos_privacy::fire_initial_prompts();
        // Watch the Accessibility grant continuously for the lifetime
        // of the process. On a grant, swap the warning row into its
        // "relaunch required" state (the daemon subprocess already
        // bailed and can't recover without a restart). On a REVOKE,
        // quit immediately — an active CGEventTap at
        // HeadInsertEventTap can wedge system input if the process
        // lingers after losing AX, and forcing the process to exit is
        // the only bulletproof way to guarantee the kernel tears the
        // tap down.
        let window_weak = window.downgrade();
        let app_weak = app.downgrade();
        macos_privacy::watch_accessibility_state(move |change| match change {
            macos_privacy::AccessibilityChange::Granted => {
                if let Some(window) = window_weak.upgrade() {
                    window.present();
                    window.refresh_capture_emulation_status();
                }
            }
            macos_privacy::AccessibilityChange::Revoked => {
                log::warn!("Accessibility revoked — quitting to avoid wedging system input");
                if let Some(app) = app_weak.upgrade() {
                    app.quit();
                }
            }
        });
    }

    // export TopLevel handle and send it to the service so that it can put the InputCapture / RemoteDesktop
    // windows on top of it using xdg-foreign.
    // The service waits for this request before creating capture / emulation, so a
    // request must be sent on every path (`None` if no handle can be provided).
    #[cfg(wayland_window_id)]
    let exported_toplevel: Rc<RefCell<Option<WaylandToplevel>>> = Default::default();
    #[cfg(wayland_window_id)]
    window.connect_show(clone!(
        #[strong]
        exported_toplevel,
        move |window| {
            // needs the surface so we have to present first!
            let toplevel = window
                .surface()
                .filter(|s| s.display().backend().is_wayland())
                .and_then(|s| s.downcast::<WaylandToplevel>().ok());
            let Some(toplevel) = toplevel else {
                window.request(FrontendRequest::WindowIdentifier(None));
                return;
            };
            let window = window.clone();
            let exported_toplevel = exported_toplevel.clone();
            toplevel.export_handle(move |toplevel, handle| {
                let id = match handle {
                    // window was closed before the export completed
                    Ok(_) if !window.is_mapped() => {
                        toplevel.unexport_handle();
                        None
                    }
                    Ok(handle) => {
                        exported_toplevel.replace(Some(toplevel.clone()));
                        Some(WindowIdentifier::Wayland(handle.to_string()))
                    }
                    Err(e) => {
                        log::warn!("failed to export toplevel handle: {e}");
                        None
                    }
                };
                window.request(FrontendRequest::WindowIdentifier(id));
            });
        }
    ));
    // The handle has to stay exported while a dialog may be attached to it, i.e. for as
    // long as the window is mapped. `unmap` is emitted when the window is hidden as well as
    // when it is destroyed (`hide` is not emitted in the latter case).
    #[cfg(wayland_window_id)]
    window.connect_unmap(move |window| {
        // must only be called if the handle is actually exported
        if let Some(toplevel) = exported_toplevel.take() {
            toplevel.unexport_handle();
            // the handle is invalid from now on -> make the service forget it
            window.request(FrontendRequest::WindowIdentifier(None));
        }
    });
    // no window identifier available on this platform -> release the service right away
    #[cfg(not(wayland_window_id))]
    window.request(FrontendRequest::WindowIdentifier(None));

    glib::spawn_future_local(clone!(
        #[weak]
        window,
        async move {
            loop {
                let notify = receiver.recv().await.unwrap_or_else(|_| process::exit(1));
                match notify {
                    FrontendEvent::Created(handle, client, state) => {
                        window.new_client(handle, client, state)
                    }
                    FrontendEvent::Deleted(client) => window.delete_client(client),
                    FrontendEvent::State(handle, config, state) => {
                        window.update_client_config(handle, config);
                        window.update_client_state(handle, state);
                    }
                    FrontendEvent::NoSuchClient(_) => {}
                    FrontendEvent::Error(e) => window.show_toast(e.as_str()),
                    FrontendEvent::Enumerate(clients) => window.update_client_list(clients),
                    FrontendEvent::PortChanged(port, msg) => window.update_port(port, msg),
                    FrontendEvent::CaptureStatus(s) => window.set_capture(s.into()),
                    FrontendEvent::EmulationStatus(s) => window.set_emulation(s.into()),
                    FrontendEvent::AuthorizedUpdated(keys) => window.set_authorized_keys(keys),
                    FrontendEvent::PublicKeyFingerprint(fp) => window.set_pk_fp(&fp),
                    FrontendEvent::ConnectionAttempt { fingerprint } => {
                        window.request_authorization(&fingerprint);
                    }
                    FrontendEvent::DeviceConnected {
                        fingerprint: _,
                        addr,
                    } => {
                        window.show_toast(format!("device connected: {addr}").as_str());
                    }
                    FrontendEvent::DeviceEntered {
                        fingerprint: _,
                        addr,
                        pos,
                    } => {
                        window.show_toast(format!("device entered: {addr} ({pos})").as_str());
                    }
                    FrontendEvent::IncomingDisconnected(addr) => {
                        window.show_toast(format!("{addr} disconnected").as_str());
                    }
                }
            }
        }
    ));

    // `LAN_MOUSE_HIDDEN=1` starts with only the tray icon (e.g. from an
    // autostart entry), as on macOS below. The service may still be starting
    // its icon, so wait for it; if it does not appear, show the window.
    #[cfg(all(unix, not(target_os = "macos")))]
    if env::var_os("LAN_MOUSE_HIDDEN").is_some() {
        // a hidden window has no handle to report: release the service now
        // instead of after its timeout (showing the window sends the handle)
        #[cfg(wayland_window_id)]
        window.request(FrontendRequest::WindowIdentifier(None));
        let window = window.downgrade();
        let mut tries = 0;
        glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
            tries += 1;
            if lan_mouse_tray_shown() {
                return glib::ControlFlow::Break;
            }
            if tries >= 20 {
                if let Some(window) = window.upgrade() {
                    window.present();
                }
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    } else {
        window.present();
    }
    #[cfg(windows)]
    window.present();

    // On macOS, default to presenting the main window on every launch
    // so the user gets a visible confirmation that the app is running
    // — including the post-grant relaunch and normal Dock/Finder/`open`
    // launches. Opt out by setting `LAN_MOUSE_HIDDEN=1` in the
    // environment (useful for a LaunchAgent / login-item configuration
    // where the user wants the app to come up quietly into the menu
    // bar only, with no window on boot).
    #[cfg(target_os = "macos")]
    if env::var_os("LAN_MOUSE_HIDDEN").is_none() {
        window.present();
    }
}
