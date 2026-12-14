//! Listen for selection changes without reading the clipboard on every poll.

use tokio::sync::mpsc::UnboundedSender;
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat},
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
};

#[derive(Default)]
struct Watcher {
    changes: Option<UnboundedSender<()>>,
    finished: bool,
}

pub(super) fn watch(changes: &UnboundedSender<()>) -> Result<(), Box<dyn std::error::Error>> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Watcher>(&connection)?;
    let handle = queue.handle();
    let manager: ExtDataControlManagerV1 = globals.bind(&handle, 1..=1, ())?;
    let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ())?;
    let _device = manager.get_data_device(&seat, &handle, ());
    let mut watcher = Watcher::default();
    // Initial state describes a selection that predates this daemon.
    queue.roundtrip(&mut watcher)?;
    watcher.changes = Some(changes.clone());
    while !watcher.finished && !changes.is_closed() {
        queue.blocking_dispatch(&mut watcher)?;
    }
    if watcher.finished {
        return Err("Wayland clipboard data device finished".into());
    }
    Ok(())
}

delegate_noop!(Watcher: ignore ExtDataControlManagerV1);
delegate_noop!(Watcher: ignore ExtDataControlOfferV1);
delegate_noop!(Watcher: ignore wl_seat::WlSeat);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Watcher {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for Watcher {
    event_created_child!(Self, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
    ]);

    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_data_control_device_v1::Event;
        match event {
            Event::Selection { id } => {
                if let Some(offer) = id {
                    offer.destroy();
                }
                if let Some(changes) = &state.changes {
                    let _ = changes.send(());
                }
            }
            Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            Event::Finished => state.finished = true,
            _ => {}
        }
    }
}
