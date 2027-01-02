use crate::client::ClientManager;
use crate::config::local_commit;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

async fn connect(
    addr: SocketAddr,
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, LanMouseConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(e) => Err((addr, e.into())),
        }
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone()));
    }
    loop {
        match joinset.join_next().await {
            None => return Err(LanMouseConnectionError::NotConnected),
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`")
                }
            },
        };
    }
}

/// Several clients may share an address, e.g. to reach the same device from two
/// sides. Each has its own connection, as replies are attributed to the client
/// that owns the connection they arrive on.
type ConnectionKey = (ClientHandle, SocketAddr);
type Connections = HashMap<ConnectionKey, Arc<dyn Conn + Send + Sync>>;

pub(crate) struct LanMouseConnection {
    cert: Certificate,
    client_manager: ClientManager,
    conns: Rc<Mutex<Connections>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
}

impl LanMouseConnection {
    pub(crate) fn new(cert: Certificate, client_manager: ClientManager) -> Self {
        let (recv_tx, recv_rx) = channel();
        Self {
            cert,
            client_manager,
            conns: Default::default(),
            connecting: Default::default(),
            recv_rx,
            recv_tx,
            ping_response: Default::default(),
        }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        if let Some(addr) = self.client_manager.active_addr(handle) {
            let conn = {
                let conns = self.conns.lock().await;
                conns.get(&(handle, addr)).cloned()
            };
            if let Some(conn) = conn {
                if !self.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match conn.send(buf).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        disconnect(&self.client_manager, handle, addr, &self.conns).await;
                        return Err(LanMouseConnectionError::NotConnected);
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        // check if we are already trying to connect
        let mut connecting = self.connecting.lock().await;
        if !connecting.contains(&handle) {
            connecting.insert(handle);
            // connect in the background
            spawn_local(connect_to_handle(
                self.client_manager.clone(),
                self.cert.clone(),
                handle,
                self.conns.clone(),
                self.connecting.clone(),
                self.recv_tx.clone(),
                self.ping_response.clone(),
            ));
        }
        Err(LanMouseConnectionError::NotConnected)
    }
}

async fn connect_to_handle(
    client_manager: ClientManager,
    cert: Certificate,
    handle: ClientHandle,
    conns: Rc<Mutex<Connections>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) -> Result<(), LanMouseConnectionError> {
    log::info!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        conns.lock().await.insert((handle, addr), conn.clone());
        connecting.lock().await.remove(&handle);

        // Do not initiate Hello from the connect side: v0.11.0 listeners break
        // their read loop on unknown EventType::Hello, tearing down the
        // connection (#559). Instead, modern listeners send Hello on Accept and
        // `receive_loop` replies with our commit hash once it receives one.

        // poll connection for active
        spawn_local(ping_pong(
            client_manager.clone(),
            (handle, addr),
            conn.clone(),
            ping_response.clone(),
        ));

        // receiver
        spawn_local(receive_loop(
            client_manager,
            handle,
            addr,
            conn,
            conns,
            tx,
            ping_response.clone(),
        ));
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

async fn ping_pong(
    client_manager: ClientManager,
    key: ConnectionKey,
    conn: Arc<dyn Conn + Send + Sync>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) {
    let (handle, addr) = key;
    loop {
        let (buf, len) = ProtoEvent::Ping.into();

        // send 4 pings, at least one must be answered
        for _ in 0..4 {
            if !client_manager.contains(handle) {
                log::info!("client {handle} was removed, closing connection to {addr}");
                let _ = conn.close().await;
                return;
            }
            if let Err(e) = conn.send(&buf[..len]).await {
                log::warn!("{addr}: send error `{e}`, closing connection");
                let _ = conn.close().await;
                break;
            }
            log::trace!("PING >->->->->- {addr}");

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !ping_response.borrow_mut().remove(&key) {
            log::warn!("{addr} did not respond, closing connection");
            let _ = conn.close().await;
            return;
        }
    }
}

/// Receives one datagram, padded with zeros.
///
/// Older peers may send shorter events than we expect. The buffer must not be
/// reused, or the missing bytes are taken from the previous datagram.
pub(crate) async fn recv_datagram(
    conn: &(dyn Conn + Send + Sync),
) -> Result<[u8; MAX_EVENT_SIZE], webrtc_util::Error> {
    let mut buf = [0u8; MAX_EVENT_SIZE];
    conn.recv(&mut buf).await?;
    Ok(buf)
}

async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<Mutex<Connections>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) {
    let mut sent_hello = false;
    while let Ok(buf) = recv_datagram(&*conn).await {
        match buf.try_into() {
            Ok(event) => {
                log::trace!("{addr} <==<==<== {event}");
                match event {
                    ProtoEvent::Pong(b) => {
                        client_manager.set_active_addr(handle, Some(addr));
                        client_manager.set_alive(handle, b);
                        ping_response.borrow_mut().insert((handle, addr));
                    }
                    ProtoEvent::Hello { commit } => {
                        client_manager.set_peer_commit(handle, Some(commit));
                        if !sent_hello {
                            sent_hello = true;
                            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Hello {
                                commit: local_commit(),
                            }
                            .into();
                            if let Err(e) = conn.send(&buf[..len]).await {
                                log::debug!("hello reply to {addr} failed: {e}");
                            }
                        }
                    }
                    event => {
                        // `LanMouseConnection` was dropped, e.g. on exit
                        if tx.send((handle, event)).is_err() {
                            log::debug!("no longer receiving events from {addr}");
                            return;
                        }
                    }
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    disconnect(&client_manager, handle, addr, &conns).await;
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conns: &Mutex<Connections>,
) {
    log::warn!("client ({handle}) @ {addr} connection closed");
    conns.lock().await.remove(&(handle, addr));
    client_manager.set_active_addr(handle, None);
    client_manager.set_peer_commit(handle, None);
    let active: Vec<ConnectionKey> = conns.lock().await.keys().copied().collect();
    log::info!("active connections: {active:?}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto,
        listen::{LanMouseListener, ListenEvent},
    };
    use futures::StreamExt;
    use lan_mouse_proto::Position;
    use std::{
        future::Future,
        net::{IpAddr, Ipv4Addr},
        sync::RwLock,
    };
    use tokio::{task::LocalSet, time::timeout};

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn certificate() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).unwrap()
    }

    /// Answers like a device with active emulation.
    async fn run_device(mut listener: LanMouseListener) {
        while let Some(event) = listener.next().await {
            if let ListenEvent::Msg { event, addr, .. } = event {
                match event {
                    ProtoEvent::Ping => listener.reply(addr, ProtoEvent::Pong(true)).await,
                    ProtoEvent::Enter { serial, .. } => {
                        listener.reply(addr, ProtoEvent::Ack(serial)).await
                    }
                    _ => {}
                }
            }
        }
    }

    /// Starts a device that accepts `cert` and returns the port it listens on.
    async fn start_device(cert: &Certificate) -> u16 {
        let fingerprint = crypto::certificate_fingerprint(cert);
        let authorized = HashMap::from([(fingerprint, "test".to_owned())]);
        let port = std::net::UdpSocket::bind((LOCALHOST, 0))
            .and_then(|s| s.local_addr())
            .unwrap()
            .port();
        let listener = LanMouseListener::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port,
            certificate(),
            Arc::new(RwLock::new(authorized)),
        )
        .await
        .unwrap();
        spawn_local(run_device(listener));
        port
    }

    fn add_client(clients: &ClientManager, port: u16) -> ClientHandle {
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![LOCALHOST]);
        clients.set_port(handle, port);
        handle
    }

    async fn run(test: impl Future<Output = ()>) {
        LocalSet::new()
            .run_until(timeout(Duration::from_secs(20), test))
            .await
            .expect("timed out");
    }

    async fn enter(connection: &LanMouseConnection, handle: ClientHandle) {
        let enter = ProtoEvent::Enter {
            position: Position::Left,
            serial: 1,
        };
        while connection.send(enter, handle).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn acknowledged_client(connection: &mut LanMouseConnection) -> ClientHandle {
        loop {
            if let (handle, ProtoEvent::Ack(_)) = connection.recv().await {
                return handle;
            }
        }
    }

    #[tokio::test]
    async fn short_datagram_is_padded_with_zeros() {
        run(async {
            let sender = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            let receiver = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            sender
                .connect(receiver.local_addr().unwrap())
                .await
                .unwrap();
            receiver
                .connect(sender.local_addr().unwrap())
                .await
                .unwrap();

            for datagram in [&[0xff; MAX_EVENT_SIZE][..], &[1, 2]] {
                sender.send(datagram).await.unwrap();
                let mut expected = [0; MAX_EVENT_SIZE];
                expected[..datagram.len()].copy_from_slice(datagram);
                assert_eq!(recv_datagram(&receiver).await.unwrap(), expected);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn receiving_after_the_connection_was_dropped_does_not_panic() {
        run(async {
            let peer = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            let conn = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            let addr = peer.local_addr().unwrap();
            conn.connect(addr).await.unwrap();
            peer.connect(conn.local_addr().unwrap()).await.unwrap();

            let connection = LanMouseConnection::new(certificate(), ClientManager::default());
            let tx = connection.recv_tx.clone();
            drop(connection);
            let (ack, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ack(0).into();
            peer.send(&ack[..len]).await.unwrap();
            receive_loop(
                ClientManager::default(),
                0,
                addr,
                Arc::new(conn),
                Default::default(),
                tx,
                Default::default(),
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn clients_with_the_same_address_get_their_own_replies() {
        run(async {
            let cert = certificate();
            let port = start_device(&cert).await;
            let clients = ClientManager::default();
            let left = add_client(&clients, port);
            let right = add_client(&clients, port);
            let mut connection = LanMouseConnection::new(cert, clients);

            // `left` again once `right` is connected as well
            for handle in [left, right, left] {
                enter(&connection, handle).await;
                assert_eq!(acknowledged_client(&mut connection).await, handle);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn new_client_does_not_use_the_connection_of_a_removed_one() {
        run(async {
            let cert = certificate();
            let old_port = start_device(&cert).await;
            let new_port = start_device(&cert).await;
            let clients = ClientManager::default();
            let removed = add_client(&clients, old_port);
            let connection = LanMouseConnection::new(cert, clients.clone());
            enter(&connection, removed).await;

            clients.remove_client(removed);
            let new = add_client(&clients, new_port);
            // the removed client's connection is still being pinged
            tokio::time::sleep(Duration::from_millis(1200)).await;
            enter(&connection, new).await;

            let addr = clients.active_addr(new).unwrap();
            assert_eq!(addr.port(), new_port);
            // the connection of the removed client is closed
            let conns = connection.conns.lock().await;
            assert_eq!(conns.keys().collect::<Vec<_>>(), [&(new, addr)]);
        })
        .await;
    }
}
