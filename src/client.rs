use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    rc::Rc,
};

use lan_mouse_ipc::{ClientConfig, ClientHandle, ClientState, Position};
use tokio::sync::{Notify, watch};

use crate::config::ConfigClient;

#[derive(Clone, Default)]
pub struct ClientManager {
    clients: Rc<RefCell<BTreeMap<ClientHandle, (ClientConfig, ClientState)>>>,
    /// Handles are never reused: connections and dns requests of a removed client
    /// may outlive it and would otherwise be attributed to a new one.
    next_handle: Rc<Cell<ClientHandle>>,
    /// clients whose connection state changed since the last call to `connection_changed`
    changed: Rc<RefCell<BTreeSet<ClientHandle>>>,
    change_pending: Rc<Notify>,
    connection_settings: Rc<RefCell<HashMap<ClientHandle, watch::Sender<bool>>>>,
}

impl ClientManager {
    /// Notifies whenever the endpoint or activation of the client changes. The
    /// value is whether it is active. Closed when the client is removed.
    pub(crate) fn connection_settings(
        &self,
        handle: ClientHandle,
    ) -> Option<watch::Receiver<bool>> {
        self.connection_settings
            .borrow()
            .get(&handle)
            .map(watch::Sender::subscribe)
    }

    fn notify_connection(&self, handle: ClientHandle) {
        if let Some((_, state)) = self.clients.borrow_mut().get_mut(&handle) {
            // the notification cancels a pending lookup
            state.resolving = false;
            if let Some(settings) = self.connection_settings.borrow().get(&handle) {
                settings.send_replace(state.active);
            }
        }
    }

    /// get all clients
    pub fn clients(&self) -> Vec<(ClientConfig, ClientState)> {
        self.clients.borrow().values().cloned().collect::<Vec<_>>()
    }

    pub fn add_with_config(&self, config_client: ConfigClient) -> ClientHandle {
        let config = ClientConfig {
            hostname: config_client.hostname,
            fix_ips: config_client.ips.into_iter().collect(),
            port: config_client.port,
            pos: config_client.pos,
            cmd: config_client.enter_hook,
            leave_cmd: config_client.leave_hook,
        };
        let state = ClientState {
            active: config_client.active,
            ips: HashSet::from_iter(config.fix_ips.iter().cloned()),
            ..Default::default()
        };
        let handle = self.add_client();
        self.set_config(handle, config);
        self.set_state(handle, state);
        handle
    }

    /// add a new client to this manager
    pub fn add_client(&self) -> ClientHandle {
        let handle = self.next_handle.get();
        self.next_handle.set(handle + 1);
        self.clients.borrow_mut().insert(handle, Default::default());
        let (settings, _) = watch::channel(false);
        self.connection_settings
            .borrow_mut()
            .insert(handle, settings);
        handle
    }

    /// set the config of the given client
    pub fn set_config(&self, handle: ClientHandle, config: ClientConfig) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            *c = config;
        }
        self.notify_connection(handle);
    }

    /// set the state of the given client
    pub fn set_state(&self, handle: ClientHandle, state: ClientState) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            *s = state;
        }
        self.notify_connection(handle);
    }

    /// activate the given client
    /// returns, whether the client was activated
    pub fn activate_client(&self, handle: ClientHandle) -> bool {
        let changed = match self.clients.borrow_mut().get_mut(&handle) {
            Some((_, s)) if !s.active => {
                s.active = true;
                true
            }
            _ => false,
        };
        if changed {
            self.notify_connection(handle);
        }
        changed
    }

    /// deactivate the given client
    /// returns, whether the client was deactivated
    pub fn deactivate_client(&self, handle: ClientHandle) -> bool {
        let changed = match self.clients.borrow_mut().get_mut(&handle) {
            Some((_, s)) if s.active => {
                s.active = false;
                true
            }
            _ => false,
        };
        if changed {
            self.notify_connection(handle);
        }
        changed
    }

    /// find a client by its address
    pub fn get_client(&self, addr: SocketAddr) -> Option<ClientHandle> {
        // since there shouldn't be more than a handful of clients at any given
        // time this is likely faster than using a HashMap
        self.clients.borrow().iter().find_map(|(k, (_, s))| {
            if s.active && s.ips.contains(&addr.ip()) {
                Some(*k)
            } else {
                None
            }
        })
    }

    /// get the client at the given position
    pub fn client_at(&self, pos: Position) -> Option<ClientHandle> {
        self.clients.borrow().iter().find_map(|(k, (c, s))| {
            if s.active && c.pos == pos {
                Some(*k)
            } else {
                None
            }
        })
    }

    pub(crate) fn get_hostname(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow_mut()
            .get_mut(&handle)
            .and_then(|(c, _)| c.hostname.clone())
    }

    /// get the position of the corresponding client
    pub(crate) fn get_pos(&self, handle: ClientHandle) -> Option<Position> {
        self.clients.borrow().get(&handle).map(|(c, _)| c.pos)
    }

    /// remove a client from the list
    pub fn remove_client(&self, client: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.connection_settings.borrow_mut().remove(&client);
        self.clients.borrow_mut().remove(&client)
    }

    /// get the config & state of the given client
    pub fn get_state(&self, handle: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.clients.borrow().get(&handle).cloned()
    }

    /// get the current config & state of all clients
    pub fn get_client_states(&self) -> Vec<(ClientHandle, ClientConfig, ClientState)> {
        self.clients
            .borrow()
            .iter()
            .map(|(k, v)| (*k, v.0.clone(), v.1.clone()))
            .collect()
    }

    /// update the fix ips of the client
    pub fn set_fix_ips(&self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            if c.fix_ips == fix_ips {
                return;
            }
            c.fix_ips = fix_ips;
        }
        self.update_ips(handle);
        self.notify_connection(handle);
    }

    /// update the dns-ips of the client
    pub fn set_dns_ips(&self, handle: ClientHandle, dns_ips: Vec<IpAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.dns_ips = dns_ips
        }
        self.update_ips(handle);
    }

    fn update_ips(&self, handle: ClientHandle) {
        if let Some((c, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.ips = c
                .fix_ips
                .iter()
                .cloned()
                .chain(s.dns_ips.iter().cloned())
                .collect::<HashSet<_>>();
        }
    }

    /// update the hostname of the given client
    /// this automatically clears the active ip address and ips from dns
    pub fn set_hostname(&self, handle: ClientHandle, hostname: Option<String>) -> bool {
        let mut clients = self.clients.borrow_mut();
        let Some((c, s)) = clients.get_mut(&handle) else {
            return false;
        };

        // hostname changed
        if c.hostname != hostname {
            c.hostname = hostname;
            s.active_addr = None;
            s.dns_ips.clear();
            drop(clients);
            self.update_ips(handle);
            self.notify_connection(handle);
            true
        } else {
            false
        }
    }

    /// update the port of the client
    pub(crate) fn set_port(&self, handle: ClientHandle, port: u16) {
        let changed = match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, _)) if c.port != port => {
                c.port = port;
                true
            }
            _ => false,
        };
        if changed {
            self.notify_connection(handle);
        }
    }

    /// update the position of the client
    /// returns true, if a change in capture position is required (pos changed & client is active)
    pub(crate) fn set_pos(&self, handle: ClientHandle, pos: Position) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, s)) if c.pos != pos => {
                log::info!("update pos {handle} {} -> {}", c.pos, pos);
                c.pos = pos;
                s.active
            }
            _ => false,
        }
    }

    /// update the enter hook command of the client
    pub(crate) fn set_enter_hook(&self, handle: ClientHandle, enter_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(&handle) {
            c.cmd = enter_hook;
        }
    }

    /// update the leave hook command of the client
    pub(crate) fn set_leave_hook(&self, handle: ClientHandle, leave_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(&handle) {
            c.leave_cmd = leave_hook;
        }
    }

    /// set resolving status of the client
    pub(crate) fn set_resolving(&self, handle: ClientHandle, status: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.resolving = status;
        }
    }

    /// get the enter hook command
    pub(crate) fn get_enter_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.cmd.clone())
    }

    /// get the leave hook command
    pub(crate) fn get_leave_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.leave_cmd.clone())
    }

    /// returns all clients that are currently registered
    pub(crate) fn registered_clients(&self) -> Vec<ClientHandle> {
        self.clients.borrow().keys().copied().collect()
    }

    /// returns all clients that are currently active
    pub(crate) fn active_clients(&self) -> Vec<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .filter(|(_, (_, s))| s.active)
            .map(|(h, _)| *h)
            .collect()
    }

    pub(crate) fn set_active_addr(&self, handle: ClientHandle, addr: Option<SocketAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            // called for every pong => only report actual changes
            if s.active_addr != addr {
                s.active_addr = addr;
                self.mark_changed(handle);
            }
        }
    }

    fn mark_changed(&self, handle: ClientHandle) {
        self.changed.borrow_mut().insert(handle);
        self.change_pending.notify_one();
    }

    /// Waits until the active address or peer commit of any client was changed by
    /// its connection and returns the affected clients.
    pub(crate) async fn connection_changed(&self) -> BTreeSet<ClientHandle> {
        loop {
            let changed = self.changed.take();
            if !changed.is_empty() {
                return changed;
            }
            self.change_pending.notified().await;
        }
    }

    pub(crate) fn set_alive(&self, handle: ClientHandle, alive: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.alive = alive;
        }
    }

    pub(crate) fn set_peer_commit(&self, handle: ClientHandle, commit: Option<[u8; 8]>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            if s.peer_commit != commit {
                s.peer_commit = commit;
                self.mark_changed(handle);
            }
        }
    }

    pub(crate) fn alive(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(_, s)| s.alive)
            .unwrap_or(false)
    }

    pub(crate) fn get_port(&self, handle: ClientHandle) -> Option<u16> {
        self.clients.borrow().get(&handle).map(|(c, _)| c.port)
    }

    pub(crate) fn get_ips(&self, handle: ClientHandle) -> Option<HashSet<IpAddr>> {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(_, s)| s.ips.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[test]
    fn connection_changes_are_reported_once() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        let addr = Some("192.168.0.2:4242".parse().unwrap());
        assert_eq!(clients.connection_changed().now_or_never(), None);

        clients.set_active_addr(handle, addr);
        let changed = clients.connection_changed().now_or_never();
        assert_eq!(changed, Some(BTreeSet::from([handle])));

        // unchanged, e.g. on every pong
        clients.set_active_addr(handle, addr);
        assert_eq!(clients.connection_changed().now_or_never(), None);

        clients.set_active_addr(handle, None);
        let changed = clients.connection_changed().now_or_never();
        assert_eq!(changed, Some(BTreeSet::from([handle])));
    }
}
