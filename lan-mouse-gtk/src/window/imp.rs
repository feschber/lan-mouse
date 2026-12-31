use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::subclass::prelude::*;
use adw::{ActionRow, ComboRow, PreferencesGroup, ToastOverlay, prelude::*};
use glib::subclass::InitializingObject;
use gtk::glib::{SignalHandlerId, clone};
use gtk::{Button, CompositeTemplate, Entry, Image, Label, ListBox, gdk, gio, glib};

use lan_mouse_ipc::{Backends, DEFAULT_PORT, FrontendRequest, FrontendRequestWriter};

use crate::authorization_window::AuthorizationWindow;

#[derive(CompositeTemplate, Default)]
#[template(resource = "/de/feschber/LanMouse/window.ui")]
pub struct Window {
    #[template_child]
    pub authorized_placeholder: TemplateChild<ActionRow>,
    #[template_child]
    pub fingerprint_row: TemplateChild<ActionRow>,
    #[template_child]
    pub port_edit_apply: TemplateChild<Button>,
    #[template_child]
    pub port_edit_cancel: TemplateChild<Button>,
    #[template_child]
    pub client_list: TemplateChild<ListBox>,
    #[template_child]
    pub client_placeholder: TemplateChild<ActionRow>,
    #[template_child]
    pub port_entry: TemplateChild<Entry>,
    #[template_child]
    pub hostname_copy_icon: TemplateChild<Image>,
    #[template_child]
    pub hostname_label: TemplateChild<Label>,
    #[template_child]
    pub toast_overlay: TemplateChild<ToastOverlay>,
    #[template_child]
    pub capture_emulation_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub capture_status_row: TemplateChild<ActionRow>,
    #[template_child]
    pub emulation_status_row: TemplateChild<ActionRow>,
    #[template_child]
    pub input_emulation_button: TemplateChild<Button>,
    #[template_child]
    pub input_capture_button: TemplateChild<Button>,
    #[template_child]
    pub capture_backend_row: TemplateChild<ComboRow>,
    #[template_child]
    pub emulation_backend_row: TemplateChild<ComboRow>,
    #[template_child]
    pub authorized_list: TemplateChild<ListBox>,
    pub clients: RefCell<Option<gio::ListStore>>,
    pub authorized: RefCell<Option<gio::ListStore>>,
    pub frontend_request_writer: RefCell<Option<FrontendRequestWriter>>,
    pub port: Cell<u16>,
    pub capture_active: Cell<bool>,
    pub emulation_active: Cell<bool>,
    pub authorization_window: RefCell<Option<AuthorizationWindow>>,
    capture_backend_handler: RefCell<Option<SignalHandlerId>>,
    capture_backend_descriptions: Descriptions,
    emulation_backend_handler: RefCell<Option<SignalHandlerId>>,
    emulation_backend_descriptions: Descriptions,
}

/// The first entry of a backend row, the available backends follow.
const AUTOMATIC: &str = "automatic";
const AUTOMATIC_DESCRIPTION: &str =
    "Recommended. Uses the backend that is best suited for your desktop environment.";

/// Descriptions of the entries of a backend row.
type Descriptions = Rc<RefCell<Vec<String>>>;

/// Creates the entries of the dropdown menu, like the default ones but with tooltips.
///
/// GTK crashes if the factory of a list that is already in use is replaced, so
/// this must only be set once per row.
fn backend_list_factory(row: &ComboRow, descriptions: Descriptions) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(clone!(
        #[weak]
        row,
        move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
            let label = Label::builder().xalign(0.).hexpand(true).build();
            item.property_expression("item")
                .chain_property::<gtk::StringObject>("string")
                .bind(&label, "label", gtk::Widget::NONE);
            let checkmark = Image::from_icon_name("object-select-symbolic");
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            content.append(&label);
            content.append(&checkmark);
            // whenever the menu is opened
            content.connect_map(clone!(
                #[weak]
                item,
                #[strong]
                descriptions,
                move |content| {
                    let selected = item.position() == row.selected();
                    checkmark.set_opacity(if selected { 1. } else { 0. });
                    let descriptions = descriptions.borrow();
                    let description = descriptions.get(item.position() as usize);
                    // the parent includes the padding around the content
                    let entry = content.parent().unwrap_or(content.clone().upcast());
                    entry.set_tooltip_text(description.map(String::as_str));
                }
            ));
            item.set_child(Some(&content));
        }
    ));
    factory
}

/// Shows `backends` without triggering `handler`.
fn update_backend_row(
    row: &ComboRow,
    handler: &RefCell<Option<SignalHandlerId>>,
    descriptions: &Descriptions,
    backends: &Backends,
) {
    let handler = handler.borrow();
    let handler = handler.as_ref().expect("signal handler");
    row.block_signal(handler);

    let available = backends.available.iter().map(|b| b.description.clone());
    descriptions.replace(
        std::iter::once(AUTOMATIC_DESCRIPTION.to_owned())
            .chain(available)
            .collect(),
    );
    let available = backends.available.iter().map(|b| b.name.as_str());
    let items: Vec<&str> = std::iter::once(AUTOMATIC).chain(available).collect();
    row.set_model(Some(&gtk::StringList::new(&items)));
    let selected = backends.selected.as_ref();
    let index = selected.and_then(|s| backends.available.iter().position(|b| b.name == *s));
    row.set_selected(index.map_or(0, |i| i as u32 + 1));

    // otherwise the backend in use is the selected one
    let active = backends.active.as_ref().filter(|_| selected.is_none());
    row.set_subtitle(&match active.map(String::as_str) {
        // the fallback for input emulation, discards all input
        Some("dummy") => "no suitable backend found".to_owned(),
        Some(b) => format!("recommended: {b}"),
        None => String::new(),
    });
    row.set_visible(backends.available.len() > 1);

    row.set_tooltip_text(Some(&descriptions.borrow()[row.selected() as usize]));

    row.unblock_signal(handler);
}

/// Shows why capture / emulation is disabled below the regular subtitle.
#[cfg(not(target_os = "macos"))]
fn update_status_row(row: &ActionRow, subtitle: &str, error: Option<&str>) {
    let subtitle = match error {
        // subtitles are parsed as markup
        Some(e) => format!("{subtitle}\n{}", glib::markup_escape_text(e)),
        None => subtitle.to_owned(),
    };
    row.set_subtitle(&subtitle);
}

fn selected_backend(row: &ComboRow) -> Option<String> {
    if row.selected() == 0 {
        return None;
    }
    let item = row.selected_item().and_downcast::<gtk::StringObject>()?;
    Some(item.string().into())
}

#[glib::object_subclass]
impl ObjectSubclass for Window {
    // `NAME` needs to match `class` attribute of template
    const NAME: &'static str = "LanMouseWindow";
    const ABSTRACT: bool = false;

    type Type = super::Window;
    type ParentType = adw::ApplicationWindow;

    fn class_init(klass: &mut Self::Class) {
        klass.bind_template();
        klass.bind_template_callbacks();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

#[gtk::template_callbacks]
impl Window {
    #[template_callback]
    fn handle_add_client_pressed(&self, _button: &Button) {
        self.obj().request_client_create();
    }

    #[template_callback]
    fn handle_copy_hostname(&self, _: &Button) {
        if let Ok(hostname) = hostname::get() {
            let display = gdk::Display::default().unwrap();
            let clipboard = display.clipboard();
            clipboard.set_text(hostname.to_str().expect("hostname: invalid utf8"));
            let icon = self.hostname_copy_icon.clone();
            icon.set_icon_name(Some("emblem-ok-symbolic"));
            icon.set_css_classes(&["success"]);
            glib::spawn_future_local(clone!(
                #[weak]
                icon,
                async move {
                    glib::timeout_future_seconds(1).await;
                    icon.set_icon_name(Some("edit-copy-symbolic"));
                    icon.set_css_classes(&[]);
                }
            ));
        }
    }

    #[template_callback]
    fn handle_copy_fingerprint(&self, button: &Button) {
        let fingerprint: String = self.fingerprint_row.property("subtitle");
        let display = gdk::Display::default().unwrap();
        let clipboard = display.clipboard();
        clipboard.set_text(&fingerprint);
        button.set_icon_name("emblem-ok-symbolic");
        button.set_css_classes(&["success"]);
        glib::spawn_future_local(clone!(
            #[weak]
            button,
            async move {
                glib::timeout_future_seconds(1).await;
                button.set_icon_name("edit-copy-symbolic");
                button.set_css_classes(&[]);
            }
        ));
    }

    #[template_callback]
    fn handle_port_changed(&self, _entry: &Entry) {
        self.port_edit_apply.set_visible(true);
        self.port_edit_cancel.set_visible(true);
    }

    #[template_callback]
    fn handle_port_edit_apply(&self) {
        self.obj().request_port_change();
    }

    #[template_callback]
    fn handle_port_edit_cancel(&self) {
        log::debug!("cancel port edit");
        self.port_entry
            .set_text(self.port.get().to_string().as_str());
        self.port_edit_apply.set_visible(false);
        self.port_edit_cancel.set_visible(false);
    }

    #[template_callback]
    fn handle_emulation(&self) {
        // On macOS the emulation_status_row is hidden — capture_status_row
        // acts as the shared warning (see update_capture_emulation_status).
        // This handler still fires for the non-macOS platforms where the
        // emulation row is distinct.
        self.obj().request_emulation();
    }

    #[template_callback]
    fn handle_capture(&self) {
        #[cfg(target_os = "macos")]
        {
            use crate::macos_privacy;
            if macos_privacy::accessibility_granted() {
                // AX granted but the row is still visible => the daemon
                // subprocess bailed before AX was in place and needs a
                // fresh process.
                log::info!("capture row clicked in relaunch-required state");
                let Some(app) = self.obj().application() else {
                    log::error!("failed to relaunch: window has no application");
                    self.obj().show_toast("Failed to relaunch Lan Mouse");
                    return;
                };
                match macos_privacy::relaunch_bundle() {
                    Ok(()) => app.quit(),
                    Err(error) => {
                        log::error!("failed to schedule app relaunch: {error}");
                        self.obj().show_toast("Failed to relaunch Lan Mouse");
                    }
                }
                return;
            }
            log::info!("capture row clicked in AX-missing state, opening pane");
            macos_privacy::open_accessibility_settings();
        }
        self.obj().request_capture();
    }

    #[template_callback]
    fn handle_add_cert_fingerprint(&self, _button: &Button) {
        self.obj().open_fingerprint_dialog(None);
    }

    pub fn set_capture_backends(&self, backends: &Backends) {
        update_backend_row(
            &self.capture_backend_row,
            &self.capture_backend_handler,
            &self.capture_backend_descriptions,
            backends,
        );
        // on macOS the row shows which permission is missing
        #[cfg(not(target_os = "macos"))]
        update_status_row(
            &self.capture_status_row,
            "required for outgoing and incoming connections",
            backends.error.as_deref(),
        );
    }

    pub fn set_emulation_backends(&self, backends: &Backends) {
        update_backend_row(
            &self.emulation_backend_row,
            &self.emulation_backend_handler,
            &self.emulation_backend_descriptions,
            backends,
        );
        #[cfg(not(target_os = "macos"))]
        update_status_row(
            &self.emulation_status_row,
            "required for incoming connections",
            backends.error.as_deref(),
        );
    }

    fn setup_backend_rows(&self) {
        for (row, descriptions) in [
            (
                &self.capture_backend_row,
                &self.capture_backend_descriptions,
            ),
            (
                &self.emulation_backend_row,
                &self.emulation_backend_descriptions,
            ),
        ] {
            let factory = backend_list_factory(row, descriptions.clone());
            row.set_list_factory(Some(&factory));
        }
        let handler = self.capture_backend_row.connect_selected_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |row| {
                let backend = selected_backend(row);
                window
                    .obj()
                    .request(FrontendRequest::SetCaptureBackend(backend));
            }
        ));
        self.capture_backend_handler.replace(Some(handler));
        let handler = self.emulation_backend_row.connect_selected_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |row| {
                let backend = selected_backend(row);
                window
                    .obj()
                    .request(FrontendRequest::SetEmulationBackend(backend));
            }
        ));
        self.emulation_backend_handler.replace(Some(handler));
    }

    pub fn set_port(&self, port: u16) {
        self.port.set(port);
        if port == DEFAULT_PORT {
            self.port_entry.set_text("");
        } else {
            self.port_entry.set_text(format!("{port}").as_str());
        }
        self.port_edit_apply.set_visible(false);
        self.port_edit_cancel.set_visible(false);
    }
}

impl ObjectImpl for Window {
    fn constructed(&self) {
        if let Ok(hostname) = hostname::get() {
            self.hostname_label
                .set_text(hostname.to_str().expect("hostname: invalid utf8"));
        }
        self.parent_constructed();
        self.set_port(DEFAULT_PORT);
        self.setup_backend_rows();
        let obj = self.obj();
        obj.setup_icon();
        obj.setup_clients();
        obj.setup_authorized();
    }
}

impl WidgetImpl for Window {}
impl WindowImpl for Window {}
impl ApplicationWindowImpl for Window {}
impl AdwApplicationWindowImpl for Window {}
