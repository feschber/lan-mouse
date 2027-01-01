use crate::{client::ClientManager, config::local_commit, dns::DnsLookup};
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    net::SocketAddr,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::{Notify, watch},
    task::{JoinHandle, JoinSet, spawn_local},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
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
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);

type Transport = Arc<dyn Conn + Send + Sync>;

async fn connect(
    addr: SocketAddr,
    cert: Certificate,
) -> Result<(Transport, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let bind_addr = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let conn = Arc::new(
        UdpSocket::bind(bind_addr)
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
    tokio::select! {
        _ = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT) => {
            Err((addr, LanMouseConnectionError::Timeout))
        },
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(error) => Err((addr, error.into())),
        }
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
) -> Result<(Transport, SocketAddr), LanMouseConnectionError> {
    let mut attempts = JoinSet::new();
    for &addr in addrs {
        attempts.spawn_local(connect(addr, cert.clone()));
    }
    while let Some(result) = attempts.join_next().await {
        match result {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err((addr, error))) => log::warn!("failed to connect to {addr}: {error}"),
            Err(error) => log::warn!("connection task failed: {error}"),
        }
    }
    Err(LanMouseConnectionError::NotConnected)
}

struct ActiveConnection {
    conn: Transport,
    failed: CancellationToken,
    settings: watch::Receiver<bool>,
}

struct ConnectionContext {
    cert: Certificate,
    clients: ClientManager,
    dns: DnsLookup,
    conns: RefCell<HashMap<ClientHandle, ActiveConnection>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    stop: CancellationToken,
}

struct ConnectionWorker {
    /// ends the current backoff delay early
    retry_now: Rc<Notify>,
    task: JoinHandle<()>,
}

/// Shared control; workers retain only their context, not this task registry.
pub(crate) struct ConnectionHandle {
    context: Rc<ConnectionContext>,
    workers: RefCell<HashMap<ClientHandle, ConnectionWorker>>,
}

pub(crate) struct LanMouseConnection {
    handle: Rc<ConnectionHandle>,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
}

impl LanMouseConnection {
    pub(crate) fn new(cert: Certificate, clients: ClientManager, dns: DnsLookup) -> Self {
        let (tx, recv_rx) = channel();
        Self {
            handle: Rc::new(ConnectionHandle {
                context: Rc::new(ConnectionContext {
                    cert,
                    clients,
                    dns,
                    tx,
                    conns: Default::default(),
                    stop: CancellationToken::new(),
                }),
                workers: Default::default(),
            }),
            recv_rx,
        }
    }

    pub(crate) fn handle(&self) -> Rc<ConnectionHandle> {
        self.handle.clone()
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let active = self
            .handle
            .context
            .conns
            .borrow()
            .get(&handle)
            .and_then(|active| {
                if active.failed.is_cancelled()
                    || !matches!(active.settings.has_changed(), Ok(false))
                {
                    None
                } else {
                    Some((active.conn.clone(), active.failed.clone()))
                }
            });
        if let Some((conn, failed)) = active {
            if !self.handle.context.clients.alive(handle) {
                return Err(LanMouseConnectionError::TargetEmulationDisabled);
            }
            let (buf, len) = event.into();
            if let Err(error) = conn.send(&buf[..len]).await {
                failed.cancel();
                return Err(error.into());
            }
            log::trace!("{event} >->->->->- client {handle}");
            return Ok(());
        }
        self.handle.connect(handle);
        Err(LanMouseConnectionError::NotConnected)
    }

    pub(crate) async fn terminate(&mut self) {
        self.handle.context.stop.cancel();
        let workers = std::mem::take(&mut *self.handle.workers.borrow_mut());
        for (_, worker) in workers {
            if let Err(error) = worker.task.await {
                log::warn!("connection worker failed: {error}");
            }
        }
    }
}

impl ConnectionHandle {
    /// Ensures that the client's worker is running and not waiting to retry.
    pub(crate) fn connect(&self, handle: ClientHandle) {
        let Some(settings) = self.context.clients.connection_settings(handle) else {
            return;
        };
        if !*settings.borrow() || self.context.stop.is_cancelled() {
            return;
        }
        let mut workers = self.workers.borrow_mut();
        workers.retain(|_, worker| !worker.task.is_finished());
        if let Some(worker) = workers.get(&handle) {
            worker.retry_now.notify_waiters();
            return;
        }
        let retry_now = Rc::new(Notify::new());
        let task = spawn_local(run_connection(
            self.context.clone(),
            handle,
            settings,
            retry_now.clone(),
        ));
        workers.insert(handle, ConnectionWorker { retry_now, task });
    }
}

impl Drop for LanMouseConnection {
    fn drop(&mut self) {
        self.handle.context.stop.cancel();
    }
}

impl ConnectionContext {
    async fn connect_to_handle(
        &self,
        handle: ClientHandle,
        settings: watch::Receiver<bool>,
    ) -> Result<(Transport, SocketAddr), LanMouseConnectionError> {
        if let Some(hostname) = self.clients.get_hostname(handle) {
            // The resolver acknowledges only after the service applies fresh IPs.
            if !self.dns.resolve(handle, hostname, settings).await {
                return Err(LanMouseConnectionError::NotConnected);
            }
        }
        let ips = self
            .clients
            .get_ips(handle)
            .ok_or(LanMouseConnectionError::NotConnected)?;
        let port = self.clients.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect::<Vec<_>>();
        log::info!("client {handle} connecting using refreshed addresses: {addrs:?}");
        connect_any(&addrs, self.cert.clone()).await
    }

    async fn disconnect(&self, handle: ClientHandle, conn: &Transport) {
        let owns_connection = self
            .conns
            .borrow()
            .get(&handle)
            .is_some_and(|active| Arc::ptr_eq(&active.conn, conn));
        if owns_connection {
            self.conns.borrow_mut().remove(&handle);
            self.clients.set_active_addr(handle, None);
            self.clients.set_alive(handle, false);
            self.clients.set_peer_commit(handle, None);
        }
        // Cleanup must not block reconnection when a dead DTLS peer cannot close.
        let _ = tokio::time::timeout(INITIAL_RETRY_DELAY, conn.close()).await;
    }
}

async fn run_connection(
    context: Rc<ConnectionContext>,
    handle: ClientHandle,
    mut settings: watch::Receiver<bool>,
    retry_now: Rc<Notify>,
) {
    let mut retry_delay = INITIAL_RETRY_DELAY;
    loop {
        if !*settings.borrow_and_update() || context.stop.is_cancelled() {
            return;
        }
        let attempt = context.connect_to_handle(handle, settings.clone());
        let connection = tokio::select! {
            biased;
            _ = context.stop.cancelled() => return,
            changed = settings.changed() => {
                if changed.is_err() { return; }
                retry_delay = INITIAL_RETRY_DELAY;
                continue;
            },
            result = attempt => result,
        };
        if let Ok((conn, addr)) = connection {
            let failed = CancellationToken::new();
            context.clients.set_alive(handle, false);
            context.clients.set_active_addr(handle, Some(addr));
            context.conns.borrow_mut().insert(
                handle,
                ActiveConnection {
                    conn: conn.clone(),
                    failed: failed.clone(),
                    settings: settings.clone(),
                },
            );
            log::info!("client {handle} connected @ {addr}");
            let last_pong = Cell::new(None);
            let changed = tokio::select! {
                biased;
                _ = context.stop.cancelled() => true,
                _ = settings.changed() => true,
                _ = failed.cancelled() => false,
                _ = receive_loop(&context, handle, &conn, &last_pong) => false,
                _ = ping_pong(&conn, &last_pong) => false,
            };
            context.disconnect(handle, &conn).await;
            if changed {
                retry_delay = INITIAL_RETRY_DELAY;
                if settings.has_changed().is_err() {
                    return;
                }
                continue;
            }
            if last_pong.get().is_some() {
                retry_delay = INITIAL_RETRY_DELAY;
            }
        } else if let Err(error) = connection {
            log::warn!("client {handle} connection failed: {error}");
        }
        log::info!("client {handle} retrying resolution and connection in {retry_delay:?}");
        tokio::select! {
            biased;
            _ = context.stop.cancelled() => return,
            changed = settings.changed() => {
                if changed.is_err() { return; }
                retry_delay = INITIAL_RETRY_DELAY;
            },
            // the user is trying to reach the client
            _ = retry_now.notified() => retry_delay = INITIAL_RETRY_DELAY,
            _ = tokio::time::sleep(retry_delay) => {
                retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
            },
        }
    }
}

async fn ping_pong(conn: &Transport, last_pong: &Cell<Option<Instant>>) {
    let connected = Instant::now();
    let (ping, len) = ProtoEvent::Ping.into();
    loop {
        if conn.send(&ping[..len]).await.is_err() {
            return;
        }
        tokio::time::sleep(HEARTBEAT_INTERVAL).await;
        if last_pong.get().unwrap_or(connected).elapsed() >= HEARTBEAT_TIMEOUT {
            log::warn!("peer did not respond; reconnecting");
            return;
        }
    }
}

/// Receives one datagram, padded with zeros. Fails at the end of the stream.
///
/// Older peers may send shorter events than we expect. The buffer must not be
/// reused, or the missing bytes are taken from the previous datagram.
pub(crate) async fn recv_datagram(
    conn: &(dyn Conn + Send + Sync),
) -> Result<[u8; MAX_EVENT_SIZE], webrtc_util::Error> {
    let mut buf = [0u8; MAX_EVENT_SIZE];
    match conn.recv(&mut buf).await? {
        0 => Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
        _ => Ok(buf),
    }
}

async fn receive_loop(
    context: &ConnectionContext,
    handle: ClientHandle,
    conn: &Transport,
    last_pong: &Cell<Option<Instant>>,
) {
    let mut sent_hello = false;
    while let Ok(buf) = recv_datagram(&**conn).await {
        match buf.try_into() {
            Ok(ProtoEvent::Pong(enabled)) => {
                context.clients.set_alive(handle, enabled);
                last_pong.set(Some(Instant::now()));
            }
            Ok(ProtoEvent::Hello { commit }) => {
                context.clients.set_peer_commit(handle, Some(commit));
                // Only answer the listener's Hello, never initiate it: v0.11.0
                // listeners drop the connection on unknown event types (#559).
                if !sent_hello {
                    sent_hello = true;
                    let (hello, len) = ProtoEvent::Hello {
                        commit: local_commit(),
                    }
                    .into();
                    if let Err(error) = conn.send(&hello[..len]).await {
                        log::debug!("hello reply failed: {error}");
                    }
                }
            }
            Ok(event) => {
                log::trace!("client {handle} <==<==<== {event}");
                if context.tx.send((handle, event)).is_err() {
                    return;
                }
            }
            Err(error) => log::debug!("ignoring undecodable event: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::DnsResolver;
    use futures::FutureExt;
    use tokio::{sync::mpsc, task::LocalSet};
    use webrtc_util::conn::conn_pipe::pipe;

    fn client() -> (ClientManager, ClientHandle) {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_hostname(handle, Some("peer.local".into()));
        clients.activate_client(handle);
        (clients, handle)
    }

    fn connection(clients: ClientManager, resolver: &DnsResolver) -> LanMouseConnection {
        LanMouseConnection::new(
            Certificate::generate_self_signed(Vec::new()).unwrap(),
            clients,
            resolver.lookup(),
        )
    }

    async fn drive_dns(mut resolver: DnsResolver, clients: ClientManager, stop: CancellationToken) {
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                event = resolver.event() => { event.apply(&clients); },
            }
        }
        resolver.terminate().await;
    }

    #[tokio::test]
    async fn eof_does_not_replay_the_last_received_event() {
        LocalSet::new()
            .run_until(async {
                let (clients, handle) = client();
                let mut resolver = DnsResolver::new().unwrap();
                let mut connection = connection(clients, &resolver);
                let (reader, writer) = pipe();
                let reader: Transport = Arc::new(reader);
                let (data, len) = ProtoEvent::Leave(42).into();
                writer.send(&data[..len]).await.unwrap();
                writer.send(&[]).await.unwrap();
                let last_pong = Cell::new(None);
                tokio::time::timeout(
                    Duration::from_secs(1),
                    receive_loop(&connection.handle.context, handle, &reader, &last_pong),
                )
                .await
                .expect("EOF did not stop the receiver");
                assert!(matches!(
                    connection.recv().await,
                    (_, ProtoEvent::Leave(42))
                ));
                assert!(
                    connection.recv().now_or_never().is_none(),
                    "EOF replayed input"
                );
                connection.terminate().await;
                resolver.terminate().await;
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn hello_is_never_initiated_and_answered_only_once() {
        LocalSet::new().run_until(async {
        let (clients, handle) = client();
        let mut resolver = DnsResolver::new().unwrap();
        let mut connection = connection(clients.clone(), &resolver);
        let (conn, peer) = pipe();
        let conn: Transport = Arc::new(conn);
        let last_pong = Cell::new(None);
        let peer_script = async {
            let mut data = [0; MAX_EVENT_SIZE];
            // v0.11.0 listeners disconnect on Hello, so only pings may arrive.
            for _ in 0..2 {
                peer.recv(&mut data).await.unwrap();
                assert!(matches!(ProtoEvent::try_from(data), Ok(ProtoEvent::Ping)));
            }
            let (hello, len) = ProtoEvent::Hello {
                commit: *b"deadbeef",
            }
            .into();
            peer.send(&hello[..len]).await.unwrap();
            peer.send(&hello[..len]).await.unwrap();
            let mut replies = 0;
            for _ in 0..3 {
                peer.recv(&mut data).await.unwrap();
                if matches!(ProtoEvent::try_from(data), Ok(ProtoEvent::Hello { .. })) {
                    replies += 1;
                }
            }
            replies
        };
        let replies = tokio::select! {
            _ = receive_loop(&connection.handle.context, handle, &conn, &last_pong) => panic!("receiver stopped"),
            _ = ping_pong(&conn, &last_pong) => panic!("heartbeat stopped"),
            replies = peer_script => replies,
        };
        assert_eq!(replies, 1);
        assert_eq!(
            clients.get_state(handle).unwrap().1.peer_commit,
            Some(*b"deadbeef")
        );
        connection.terminate().await;
        resolver.terminate().await;
        }).await;
    }

    #[tokio::test]
    async fn old_transport_cleanup_preserves_a_new_connection_to_the_same_client() {
        LocalSet::new()
            .run_until(async {
                let (clients, handle) = client();
                let mut resolver = DnsResolver::new().unwrap();
                let mut connection = connection(clients.clone(), &resolver);
                let (old, _old_peer) = pipe();
                let old: Transport = Arc::new(old);
                let (new, new_peer) = pipe();
                let new: Transport = Arc::new(new);
                let settings = clients.connection_settings(handle).unwrap();
                clients.set_active_addr(handle, Some("127.0.0.2:4242".parse().unwrap()));
                clients.set_alive(handle, true);
                connection.handle.context.conns.borrow_mut().insert(
                    handle,
                    ActiveConnection {
                        conn: new,
                        failed: CancellationToken::new(),
                        settings: settings.clone(),
                    },
                );
                connection.handle.context.disconnect(handle, &old).await;
                connection.send(ProtoEvent::Leave(7), handle).await.unwrap();
                let mut data = [0; MAX_EVENT_SIZE];
                new_peer.recv(&mut data).await.unwrap();
                assert!(matches!(
                    ProtoEvent::try_from(data),
                    Ok(ProtoEvent::Leave(7))
                ));
                assert_eq!(
                    clients.get_state(handle).unwrap().1.active_addr,
                    Some("127.0.0.2:4242".parse().unwrap())
                );
                connection.handle.context.conns.borrow_mut().clear();
                connection.terminate().await;
                resolver.terminate().await;
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn retries_refresh_dns_with_bounded_backoff_without_more_input_and_stop_when_disabled() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (clients, handle) = client();
                let (queries, mut query_times) = mpsc::unbounded_channel();
                let resolver = DnsResolver::with_lookup(move |_| {
                    queries.send(Instant::now()).unwrap();
                    std::future::ready(Ok(Vec::new()))
                });
                let mut connection = connection(clients.clone(), &resolver);
                let stop = CancellationToken::new();
                let dns = spawn_local(drive_dns(resolver, clients.clone(), stop.clone()));
                let control = connection.handle();
                let other_control = control.clone();
                for _ in 0..20 {
                    control.connect(handle);
                    other_control.connect(handle);
                    assert!(connection.send(ProtoEvent::Ping, handle).await.is_err());
                }
                let mut previous = query_times.recv().await.unwrap();
                for delay in [1, 2, 4, 8, 16, 30, 30] {
                    let now = query_times.recv().await.unwrap();
                    assert_eq!(now.duration_since(previous), Duration::from_secs(delay));
                    previous = now;
                }
                // Entering the client must not wait for the backoff to elapse.
                tokio::time::sleep(Duration::from_secs(1)).await;
                let entered = Instant::now();
                assert!(connection.send(ProtoEvent::Ping, handle).await.is_err());
                assert_eq!(query_times.recv().await.unwrap(), entered);
                clients.deactivate_client(handle);
                assert!(
                    tokio::time::timeout(Duration::from_secs(60), query_times.recv(),)
                        .await
                        .is_err(),
                    "disabled client kept resolving"
                );
                clients.activate_client(handle);
                control.connect(handle);
                let restarted = query_times.recv().await.unwrap();
                assert_eq!(
                    query_times.recv().await.unwrap().duration_since(restarted),
                    INITIAL_RETRY_DELAY
                );
                connection.terminate().await;
                control.connect(handle);
                assert!(
                    tokio::time::timeout(Duration::from_secs(60), query_times.recv())
                        .await
                        .is_err(),
                    "a retained control handle restarted a terminated connection"
                );
                stop.cancel();
                dns.await.unwrap();
            })
            .await;
    }

    struct LookupResource(Arc<Notify>);

    impl Drop for LookupResource {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    #[tokio::test]
    async fn removing_a_client_cancels_an_inflight_lookup() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (clients, handle) = client();
                let started = Arc::new(Notify::new());
                let dropped = Arc::new(Notify::new());
                let resolver = DnsResolver::with_lookup({
                    let started = started.clone();
                    let dropped = dropped.clone();
                    move |_| {
                        let started = started.clone();
                        let resource = LookupResource(dropped.clone());
                        async move {
                            let _resource = resource;
                            started.notify_one();
                            std::future::pending::<io::Result<Vec<std::net::IpAddr>>>().await
                        }
                    }
                });
                let mut connection = connection(clients.clone(), &resolver);
                let stop = CancellationToken::new();
                let dns = spawn_local(drive_dns(resolver, clients.clone(), stop.clone()));
                connection.handle().connect(handle);
                started.notified().await;
                clients.remove_client(handle);
                tokio::time::timeout(Duration::from_secs(1), dropped.notified())
                    .await
                    .expect("removed client retained its pending lookup");
                connection.terminate().await;
                stop.cancel();
                dns.await.unwrap();
            })
            .await;
    }

    /// Behavior of connections to real listeners.
    mod listener {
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
            let listener =
                LanMouseListener::new(port, certificate(), Arc::new(RwLock::new(authorized)))
                    .await
                    .unwrap();
            spawn_local(run_device(listener));
            port
        }

        fn add_client(clients: &ClientManager, port: u16) -> ClientHandle {
            let handle = clients.add_client();
            clients.set_fix_ips(handle, vec![LOCALHOST]);
            clients.set_port(handle, port);
            clients.activate_client(handle);
            handle
        }

        fn connection(cert: Certificate, clients: ClientManager) -> LanMouseConnection {
            LanMouseConnection::new(cert, clients, DnsLookup::disconnected())
        }

        async fn run(test: impl Future<Output = ()>) {
            LocalSet::new()
                .run_until(tokio::time::timeout(Duration::from_secs(20), test))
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
        async fn clients_with_the_same_address_get_their_own_replies() {
            run(async {
                let cert = certificate();
                let port = start_device(&cert).await;
                let clients = ClientManager::default();
                let left = add_client(&clients, port);
                let right = add_client(&clients, port);
                let mut connection = connection(cert, clients);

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
                let connection = connection(cert, clients.clone());
                enter(&connection, removed).await;

                clients.remove_client(removed);
                let new = add_client(&clients, new_port);
                enter(&connection, new).await;

                let (_, state) = clients.get_state(new).unwrap();
                assert_eq!(state.active_addr.unwrap().port(), new_port);
                // the connection of the removed client is closed
                let conns = connection.handle.context.conns.borrow();
                assert_eq!(conns.keys().collect::<Vec<_>>(), [&new]);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn short_datagram_is_padded_with_zeros() {
        let (reader, writer) = pipe();
        for datagram in [&[0xff; MAX_EVENT_SIZE][..], &[1, 2]] {
            writer.send(datagram).await.unwrap();
            let mut expected = [0; MAX_EVENT_SIZE];
            expected[..datagram.len()].copy_from_slice(datagram);
            assert_eq!(recv_datagram(&reader).await.unwrap(), expected);
        }
    }

    #[cfg(target_os = "linux")]
    mod address_migration {
        use super::*;
        use std::net::IpAddr;
        use std::sync::Mutex;
        use webrtc_dtls::config::ClientAuthType::RequireAnyClientCert;
        use webrtc_util::conn::Listener;

        async fn server(ip: IpAddr, port: u16) -> impl Listener {
            webrtc_dtls::listener::listen(
                SocketAddr::new(ip, port),
                Config {
                    certificates: vec![Certificate::generate_self_signed(Vec::new()).unwrap()],
                    extended_master_secret: ExtendedMasterSecretType::Require,
                    client_auth: RequireAnyClientCert,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
        }

        fn respond(
            conn: Transport,
            stop: CancellationToken,
        ) -> (JoinHandle<()>, mpsc::UnboundedReceiver<ProtoEvent>) {
            let (tx, rx) = mpsc::unbounded_channel();
            let task = spawn_local(async move {
                let mut data = [0; MAX_EVENT_SIZE];
                let mut announced = false;
                loop {
                    let len = tokio::select! {
                        _ = stop.cancelled() => break,
                        result = conn.recv(&mut data) => match result {
                            Ok(0) | Err(_) => break,
                            Ok(len) => len,
                        },
                    };
                    data[len..].fill(0);
                    match ProtoEvent::try_from(data).unwrap() {
                        ProtoEvent::Hello { .. } => {}
                        ProtoEvent::Ping => {
                            let (data, len) = ProtoEvent::Pong(true).into();
                            conn.send(&data[..len]).await.unwrap();
                            if !announced {
                                let (data, len) = ProtoEvent::Ack(42).into();
                                conn.send(&data[..len]).await.unwrap();
                                announced = true;
                            }
                        }
                        event => {
                            let _ = tx.send(event);
                        }
                    }
                }
                let _ = conn.close().await;
            });
            (task, rx)
        }

        #[tokio::test]
        async fn a_live_client_reconnects_to_a_changed_dns_address_without_user_input() {
            tokio::task::LocalSet::new()
                .run_until(async {
                    tokio::time::timeout(Duration::from_secs(15), async {
                        let old_ip = "127.0.0.1".parse().unwrap();
                        let new_ip = "127.0.0.2".parse().unwrap();
                        let old_server = server(old_ip, 0).await;
                        let port = old_server.addr().await.unwrap().port();
                        let new_server = server(new_ip, port).await;
                        let answer = Arc::new(Mutex::new(old_ip));
                        let resolver = DnsResolver::with_lookup({
                            let answer = answer.clone();
                            move |_| std::future::ready(Ok(vec![*answer.lock().unwrap()]))
                        });
                        let (clients, handle) = client();
                        clients.set_port(handle, port);
                        let mut connection = connection(clients.clone(), &resolver);
                        let dns_stop = CancellationToken::new();
                        let dns =
                            spawn_local(drive_dns(resolver, clients.clone(), dns_stop.clone()));
                        connection.handle().connect(handle);
                        let (old_conn, _) = old_server.accept().await.unwrap();
                        let old_stop = CancellationToken::new();
                        let (old_task, mut old_input) = respond(old_conn, old_stop.clone());
                        assert!(matches!(connection.recv().await, (_, ProtoEvent::Ack(42))));
                        assert_eq!(
                            clients
                                .get_state(handle)
                                .unwrap()
                                .1
                                .active_addr
                                .unwrap()
                                .ip(),
                            old_ip
                        );
                        // The first send succeeds after activation-driven preconnection.
                        connection.send(ProtoEvent::Leave(3), handle).await.unwrap();
                        assert!(matches!(old_input.recv().await, Some(ProtoEvent::Leave(3))));
                        *answer.lock().unwrap() = new_ip;
                        old_stop.cancel();
                        old_task.await.unwrap();
                        old_server.close().await.unwrap();
                        // No send/enter call here: transport loss must drive recovery.
                        let (new_conn, _) = new_server.accept().await.unwrap();
                        let new_stop = CancellationToken::new();
                        let (new_task, mut input) = respond(new_conn, new_stop.clone());
                        assert!(matches!(connection.recv().await, (_, ProtoEvent::Ack(42))));
                        assert_eq!(
                            clients
                                .get_state(handle)
                                .unwrap()
                                .1
                                .active_addr
                                .unwrap()
                                .ip(),
                            new_ip
                        );
                        connection.send(ProtoEvent::Leave(7), handle).await.unwrap();
                        assert!(matches!(input.recv().await, Some(ProtoEvent::Leave(7))));
                        connection.terminate().await;
                        new_stop.cancel();
                        new_task.await.unwrap();
                        new_server.close().await.unwrap();
                        dns_stop.cancel();
                        dns.await.unwrap();
                    })
                    .await
                    .expect("client did not reconnect after its address changed");
                })
                .await;
        }
    }
}
