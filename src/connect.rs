use crate::client::ClientManager;
use crate::config::local_commit;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent, reliable::Outbox};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::{Cell, RefCell},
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
/// Longer than a usual round trip, but too short to notice that a key was late.
const RESEND_INTERVAL: Duration = Duration::from_millis(30);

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
type Connections = HashMap<ConnectionKey, Connection>;

#[derive(Clone)]
struct Connection {
    conn: Arc<dyn Conn + Send + Sync>,
    outbox: Rc<RefCell<Outbox>>,
    /// whether `resend` is running
    resending: Rc<Cell<bool>>,
}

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
            if let Some(connection) = conn {
                if !self.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                let packet = connection.outbox.borrow_mut().push(event);
                if packet.is_some() && !connection.resending.replace(true) {
                    spawn_local(resend(connection.clone()));
                }
                match connection.conn.send(packet.as_deref().unwrap_or(buf)).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        // the next connection must not compete with repeated events
                        connection.outbox.take();
                        disconnect(&self.client_manager, handle, addr, &self.conns).await;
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
        let connection = Connection {
            conn: conn.clone(),
            outbox: Default::default(),
            resending: Default::default(),
        };
        conns
            .lock()
            .await
            .insert((handle, addr), connection.clone());
        connecting.lock().await.remove(&handle);

        // Do not initiate Hello from the connect side: v0.11.0 listeners break
        // their read loop on unknown EventType::Hello, tearing down the
        // connection (#559). Instead, modern listeners send Hello on Accept and
        // `receive_loop` replies with our commit hash once it receives one.

        // poll connection for active
        spawn_local(ping_pong(
            client_manager.clone(),
            (handle, addr),
            conn,
            ping_response.clone(),
        ));

        // receiver
        spawn_local(receive_loop(
            client_manager,
            handle,
            addr,
            connection,
            conns,
            tx,
            ping_response.clone(),
        ));
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

/// Repeats events until the peer has them all.
async fn resend(connection: Connection) {
    loop {
        tokio::time::sleep(RESEND_INTERVAL).await;
        let Some(packet) = connection.outbox.borrow().unacknowledged() else {
            break;
        };
        // `ping_pong` notices if the connection failed for good
        let _ = connection.conn.send(&packet).await;
    }
    connection.resending.set(false);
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

/// Receives one datagram, padded with zeros, and its length.
///
/// Older peers may send shorter events than we expect. The buffer must not be
/// reused, or the missing bytes are taken from the previous datagram.
pub(crate) async fn recv_datagram<const SIZE: usize>(
    conn: &(dyn Conn + Send + Sync),
) -> Result<([u8; SIZE], usize), webrtc_util::Error> {
    let mut buf = [0u8; SIZE];
    let len = conn.recv(&mut buf).await?;
    Ok((buf, len))
}

async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    Connection { conn, outbox, .. }: Connection,
    conns: Rc<Mutex<Connections>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) {
    let mut sent_hello = false;
    while let Ok((buf, len)) = recv_datagram::<MAX_EVENT_SIZE>(&*conn).await {
        if outbox.borrow_mut().acknowledge(&buf[..len]) {
            continue;
        }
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
                    event => tx.send((handle, event)).expect("channel closed"),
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
    // nothing left to repeat
    outbox.take();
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
    use input_event::{Event, KeyboardEvent};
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
                    ProtoEvent::Enter(_) => listener.reply(addr, ProtoEvent::Ack(0)).await,
                    _ => {}
                }
            }
        }
    }

    /// Accepts `cert`. Also returns the port it listens on.
    async fn listen(cert: &Certificate) -> (u16, LanMouseListener) {
        let fingerprint = crypto::certificate_fingerprint(cert);
        let authorized = HashMap::from([(fingerprint, "test".to_owned())]);
        let authorized = Arc::new(RwLock::new(authorized));
        loop {
            let port = std::net::UdpSocket::bind((LOCALHOST, 0))
                .and_then(|s| s.local_addr())
                .unwrap()
                .port();
            // another test may have taken the port in the meantime
            if let Ok(listener) =
                LanMouseListener::new(port, certificate(), authorized.clone()).await
            {
                return (port, listener);
            }
        }
    }

    /// Starts a device that accepts `cert` and returns the port it listens on.
    async fn start_device(cert: &Certificate) -> u16 {
        let (port, listener) = listen(cert).await;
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
        while connection
            .send(ProtoEvent::Enter(Position::Left), handle)
            .await
            .is_err()
        {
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
                let received = recv_datagram(&receiver).await.unwrap();
                assert_eq!(received, (expected, datagram.len()));
            }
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

    /// A listener that answers pings and forwards all other events, a network to
    /// reach it by and a connection to it.
    async fn connected() -> (
        Network,
        Receiver<ProtoEvent>,
        LanMouseConnection,
        ClientHandle,
    ) {
        let cert = certificate();
        let (port, mut listener) = listen(&cert).await;
        let network = Network::default();
        let port = network.start(port).await;
        let (tx, received) = channel();
        spawn_local(async move {
            while let Some(event) = listener.next().await {
                if let ListenEvent::Msg { event, addr, .. } = event {
                    match event {
                        ProtoEvent::Ping => listener.reply(addr, ProtoEvent::Pong(true)).await,
                        ProtoEvent::Enter(_) => {}
                        _ => tx.send(event).unwrap(),
                    }
                }
            }
        });
        let clients = ClientManager::default();
        let handle = add_client(&clients, port);
        let connection = LanMouseConnection::new(cert, clients);
        enter(&connection, handle).await;
        // the first ping is answered
        tokio::time::sleep(Duration::from_millis(100)).await;
        (network, received, connection, handle)
    }

    /// Forwards datagrams between a client and a device.
    #[derive(Clone, Default)]
    struct Network {
        /// how many of ten datagrams get lost
        lost: Rc<Cell<u32>>,
        /// number of datagrams sent by the client
        sent: Rc<Cell<u32>>,
    }

    impl Network {
        /// Returns the port that leads to `port`.
        async fn start(&self, port: u16) -> u16 {
            let outside = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            let inside = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            inside.connect((LOCALHOST, port)).await.unwrap();
            let outside_port = outside.local_addr().unwrap().port();
            let network = self.clone();
            spawn_local(async move {
                let (mut a, mut b) = ([0; 2048], [0; 2048]);
                let mut client = None;
                for i in 0u32.. {
                    let lost = || (i.wrapping_mul(2_654_435_761) >> 16) % 10 < network.lost.get();
                    tokio::select! {
                        Ok((len, addr)) = outside.recv_from(&mut a) => {
                            client = Some(addr);
                            network.sent.set(network.sent.get() + 1);
                            if !lost() {
                                let _ = inside.send(&a[..len]).await;
                            }
                        }
                        Ok(len) = inside.recv(&mut b) => {
                            if let (false, Some(addr)) = (lost(), client) {
                                let _ = outside.send_to(&b[..len], addr).await;
                            }
                        }
                    }
                }
            });
            outside_port
        }
    }

    fn key(time: u32) -> ProtoEvent {
        ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time,
            key: 30,
            state: (time % 2) as u8,
        }))
    }

    #[tokio::test]
    async fn keys_arrive_once_and_in_order_despite_packet_loss() {
        run(async {
            let (network, mut received, connection, handle) = connected().await;
            network.lost.set(3);
            for i in 0..100 {
                connection.send(key(i), handle).await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for i in 0..100 {
                let next = timeout(Duration::from_secs(1), received.recv()).await;
                assert_eq!(next.expect("event was lost"), Some(key(i)));
            }
            // nothing arrives twice
            let next = timeout(Duration::from_millis(200), received.recv()).await;
            assert!(next.is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn key_is_repeated_without_a_next_one() {
        run(async {
            let (network, mut received, connection, handle) = connected().await;
            network.lost.set(10);
            connection.send(key(0), handle).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            network.lost.set(0);
            let next = timeout(Duration::from_millis(200), received.recv()).await;
            assert_eq!(next.expect("event was lost"), Some(key(0)));
        })
        .await;
    }

    /// A held key must not start more and more repetitions.
    #[tokio::test]
    async fn events_are_repeated_by_a_single_task() {
        run(async {
            let (network, _received, connection, handle) = connected().await;
            // each is acknowledged before the next one
            for i in 0..20 {
                connection.send(key(i), handle).await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            network.lost.set(10);
            connection.send(key(20), handle).await.unwrap();
            let before = network.sent.get();
            tokio::time::sleep(Duration::from_millis(300)).await;
            // ten repetitions and a ping
            let sent = network.sent.get() - before;
            assert!(sent < 20, "{sent} datagrams");
        })
        .await;
    }
}
