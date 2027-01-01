mod imp;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib::{self, Object};

use lan_mouse_ipc::{DEFAULT_PORT, Position};

use super::ClientObject;
use crate::client_object::ClientData;

glib::wrapper! {
    pub struct ClientRow(ObjectSubclass<imp::ClientRow>)
    @extends gtk::ListBoxRow, gtk::Widget, adw::PreferencesRow, adw::ExpanderRow,
    @implements gtk::Accessible, gtk::Actionable, gtk::Buildable, gtk::ConstraintTarget;
}

impl ClientRow {
    pub fn new(client_object: &ClientObject) -> Self {
        let client_row: Self = Object::builder().build();
        client_row
            .imp()
            .client_object
            .borrow_mut()
            .replace(client_object.clone());
        client_row
    }

    pub fn bind(&self, client_object: &ClientObject) {
        let mut bindings = self.imp().bindings.borrow_mut();

        // bind client active to switch state
        let active_binding = client_object
            .bind_property("active", &self.imp().enable_switch.get(), "state")
            .sync_create()
            .build();

        // bind client active to switch position
        let switch_position_binding = client_object
            .bind_property("active", &self.imp().enable_switch.get(), "active")
            .sync_create()
            .build();

        // bind hostname to hostname edit field
        let hostname_binding = client_object
            .bind_property("hostname", &self.imp().hostname.get(), "text")
            .transform_to(|_, v: Option<String>| {
                if let Some(hostname) = v {
                    Some(hostname)
                } else {
                    Some("".to_string())
                }
            })
            .sync_create()
            .build();

        // bind hostname to title
        let title_binding = client_object
            .bind_property("hostname", self, "title")
            .transform_to(|_, v: Option<String>| v.or(Some("<span font_style=\"italic\" font_weight=\"light\" foreground=\"darkgrey\">no hostname!</span>".to_string())))
            .sync_create()
            .build();

        // bind port to port edit field
        let port_binding = client_object
            .bind_property("port", &self.imp().port.get(), "text")
            .transform_to(|_, v: u32| {
                if v == DEFAULT_PORT as u32 {
                    Some("".to_string())
                } else {
                    Some(v.to_string())
                }
            })
            .sync_create()
            .build();

        // bind position to selected position
        let position_binding = client_object
            .bind_property("position", &self.imp().position.get(), "selected")
            .transform_to(|_, v: String| match v.as_str() {
                "right" => Some(1u32),
                "top" => Some(2u32),
                "bottom" => Some(3u32),
                _ => Some(0u32),
            })
            .sync_create()
            .build();

        // an idle spinner is invisible but still takes up space
        let spinner_visible_binding = client_object
            .bind_property(
                "resolving",
                &self.imp().dns_loading_indicator.get(),
                "visible",
            )
            .sync_create()
            .build();

        // bind resolving status to spinner
        let resolve_binding = client_object
            .bind_property(
                "resolving",
                &self.imp().dns_loading_indicator.get(),
                "spinning",
            )
            .sync_create()
            .build();

        bindings.push(active_binding);
        bindings.push(switch_position_binding);
        bindings.push(hostname_binding);
        bindings.push(title_binding);
        bindings.push(port_binding);
        bindings.push(position_binding);
        bindings.push(resolve_binding);
        bindings.push(spinner_visible_binding);

        // not bound to properties, updated by `Window::update_client_state`
        self.refresh_subtitle();
        self.refresh_ips();
    }

    pub fn unbind(&self) {
        for binding in self.imp().bindings.borrow_mut().drain(..) {
            binding.unbind();
        }
    }

    pub fn set_active(&self, active: bool) {
        self.imp().set_active(active);
    }

    pub fn set_hostname(&self, hostname: Option<String>) {
        self.imp().set_hostname(hostname);
    }

    pub fn set_port(&self, port: u16) {
        self.imp().set_port(port);
    }

    pub fn set_position(&self, pos: Position) {
        self.imp().set_pos(pos);
    }

    /// Show the current `ips` of the client and highlight `active-ip`.
    /// Called by the window after writing these properties and `peer-commit`.
    pub fn refresh_ips(&self) {
        let client_object = self.imp().client_object.borrow();
        let Some(data) = client_object.as_ref().map(ClientObject::get_data) else {
            return;
        };
        // leave enough space for the version mismatch warning to fit on one line
        let max_per_line = if peer_mismatch(&data).is_some() { 1 } else { 2 };
        self.imp()
            .set_ips(&data.ips, data.active_ip.as_deref(), max_per_line);
    }

    /// Show the port of the client or a warning, if the peer runs a different
    /// version. The version is only known while connected and if the peer is
    /// recent enough to send it, so an unknown version is not worth a warning.
    /// Called by the window after writing the `port` and `peer-commit` properties.
    pub fn refresh_subtitle(&self) {
        let client_object = self.imp().client_object.borrow();
        let Some(data) = client_object.as_ref().map(ClientObject::get_data) else {
            return;
        };
        match peer_mismatch(&data) {
            Some(peer) => {
                let local = crate::local_commit_str();
                self.add_css_class("peer-mismatch");
                // subtitles are parsed as markup and `peer` is sent by the other device
                let text = format!("version mismatch: ({local} => {peer})");
                self.set_subtitle(&glib::markup_escape_text(&text));
            }
            None => {
                self.remove_css_class("peer-mismatch");
                self.set_subtitle(&data.port.to_string());
            }
        }
    }
}

/// The version of the peer, if it is known and differs from ours.
fn peer_mismatch(data: &ClientData) -> Option<&str> {
    let peer = data.peer_commit.as_deref()?;
    (peer != crate::local_commit_str()).then_some(peer)
}
