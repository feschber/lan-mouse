use futures::{Stream, StreamExt};
use input_emulation::EmulationHandle;
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    sync::Mutex as AsyncMutex,
    task::{JoinHandle, spawn_local},
};
use webrtc_dtls::{
    config::{ClientAuthType::RequireAnyClientCert, Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
    listener::listen,
};
use webrtc_util::{Conn, Error, conn::Listener};

use crate::{connect::recv_datagram, crypto};

#[derive(Error, Debug)]
pub enum ListenerCreationError {
    #[error(transparent)]
    WebrtcUtil(#[from] webrtc_util::Error),
    #[error(transparent)]
    WebrtcDtls(#[from] webrtc_dtls::Error),
}

type ArcConn = Arc<dyn Conn + Send + Sync>;

pub(crate) enum ListenEvent {
    Msg {
        event: ProtoEvent,
        addr: SocketAddr,
        handle: EmulationHandle,
    },
    Accept {
        addr: SocketAddr,
        handle: EmulationHandle,
        fingerprint: String,
    },
    Rejected {
        fingerprint: String,
    },
}

pub(crate) struct LanMouseListener {
    listen_rx: Receiver<ListenEvent>,
    listen_tx: Sender<ListenEvent>,
    listen_task: JoinHandle<()>,
    conns: Rc<AsyncMutex<Vec<(SocketAddr, ArcConn)>>>,
    request_port_change: Sender<u16>,
    port_changed: Receiver<Result<u16, ListenerCreationError>>,
}

type VerifyPeerCertificateFn = Arc<
    dyn (Fn(&[Vec<u8>], &[CertificateDer<'static>]) -> Result<(), webrtc_dtls::Error>)
        + Send
        + Sync,
>;

impl LanMouseListener {
    pub(crate) async fn new(
        port: u16,
        cert: Certificate,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    ) -> Result<Self, ListenerCreationError> {
        let (listen_tx, listen_rx) = channel();
        let (request_port_change, mut request_port_change_rx) = channel();
        let (port_changed_tx, port_changed) = channel();
        let connection_attempts: Arc<Mutex<VecDeque<String>>> = Default::default();

        let authorized = authorized_keys.clone();
        let verify_peer_certificate: Option<VerifyPeerCertificateFn> = {
            let connection_attempts = connection_attempts.clone();
            Some(Arc::new(
                move |certs: &[Vec<u8>], _chains: &[CertificateDer<'static>]| {
                    // Not ErrVerifyDataMismatch: the accept loop would pop
                    // an unrelated entry from `connection_attempts`.
                    if certs.is_empty() {
                        return Err(webrtc_dtls::Error::ErrInvalidCertificate);
                    }
                    if certs.len() != 1 {
                        log::warn!(
                            "peer sent a chain of {} certificates, only the first (leaf) is checked",
                            certs.len()
                        );
                    }
                    let fingerprints = certs
                        .iter()
                        .map(|c| crypto::generate_fingerprint(c))
                        .collect::<Vec<_>>();
                    if authorized
                        .read()
                        .expect("lock")
                        .contains_key(&fingerprints[0])
                    {
                        Ok(())
                    } else {
                        let fingerprint = fingerprints.into_iter().next().expect("fingerprint");
                        connection_attempts
                            .lock()
                            .expect("lock")
                            .push_back(fingerprint);
                        Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
                    }
                },
            ))
        };
        let cfg = Config {
            certificates: vec![cert.clone()],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: RequireAnyClientCert,
            verify_peer_certificate,
            ..Default::default()
        };

        let listen_addr = SocketAddr::new("0.0.0.0".parse().expect("invalid ip"), port);
        let mut listener = listen(listen_addr, cfg.clone()).await?;

        let conns: Rc<AsyncMutex<Vec<(SocketAddr, ArcConn)>>> =
            Rc::new(AsyncMutex::new(Vec::new()));

        let conns_clone = conns.clone();
        let listen_task: JoinHandle<()> = {
            let listen_tx = listen_tx.clone();
            let connection_attempts = connection_attempts.clone();
            spawn_local(async move {
                loop {
                    let sleep = tokio::time::sleep(Duration::from_secs(2));
                    tokio::select! {
                        /* workaround for https://github.com/webrtc-rs/webrtc/issues/614 */
                        _ = sleep => continue,
                        c = listener.accept() => match c {
                            Ok((conn, addr)) => {
                                log::info!("dtls client connected, ip: {addr}");
                                let mut conns = conns_clone.lock().await;
                                conns.push((addr, conn.clone()));
                                let dtls_conn: &DTLSConn = conn.as_any().downcast_ref().expect("dtls conn");
                                let certs = dtls_conn.connection_state().await.peer_certificates;
                                let cert = certs.first().expect("cert");
                                let fingerprint = crypto::generate_fingerprint(cert);
                                let handle = emulation_handle(&fingerprint);
                                listen_tx.send(ListenEvent::Accept { addr, handle, fingerprint }).expect("channel closed");
                                spawn_local(read_loop(conns_clone.clone(), addr, handle, conn, listen_tx.clone()));
                            },
                            Err(e) => {
                                if let Error::Std(ref e) = e {
                                    if let Some(e) = e.0.downcast_ref::<webrtc_dtls::Error>() {
                                        match e {
                                            webrtc_dtls::Error::ErrVerifyDataMismatch => {
                                                if let Some(fingerprint) = connection_attempts.lock().expect("lock").pop_front() {
                                                    listen_tx.send(ListenEvent::Rejected { fingerprint }).expect("channel closed");
                                                }
                                            }
                                            _ => log::warn!("accept: {e}"),
                                        }
                                    } else {
                                        log::warn!("accept: {e:?}");
                                    }
                                } else {
                                    log::warn!("accept: {e:?}");
                                }
                            }
                        },
                        port = request_port_change_rx.recv() => {
                            let port = port.expect("channel closed");
                            let listen_addr = SocketAddr::new("0.0.0.0".parse().expect("invalid ip"), port);
                            match listen(listen_addr, cfg.clone()).await {
                                Ok(new_listener) => {
                                    let _ = listener.close().await;
                                    listener = new_listener;
                                    port_changed_tx.send(Ok(port)).expect("channel closed");
                                }
                                Err(e) => {
                                    log::warn!("unable to change port: {e}");
                                    port_changed_tx.send(Err(e.into())).expect("channel closed");
                                }
                            };
                        },
                    };
                }
            })
        };

        Ok(Self {
            conns,
            listen_rx,
            listen_tx,
            listen_task,
            port_changed,
            request_port_change,
        })
    }

    pub(crate) fn request_port_change(&mut self, port: u16) {
        self.request_port_change.send(port).expect("channel closed");
    }

    pub(crate) async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
        self.port_changed.recv().await.expect("channel closed")
    }

    pub(crate) async fn terminate(&mut self) {
        self.listen_task.abort();
        let conns = self.conns.lock().await;
        for (_, conn) in conns.iter() {
            let _ = conn.close().await;
        }
        self.listen_tx.close();
    }

    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let conns = self.conns.lock().await;
        for (a, conn) in conns.iter() {
            if *a == addr {
                let _ = conn.send(&buf[..len]).await;
            }
        }
    }

    pub(crate) async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String> {
        if let Some(conn) = self
            .conns
            .lock()
            .await
            .iter()
            .find(|(a, _)| *a == addr)
            .map(|(_, c)| c.clone())
        {
            let conn: &DTLSConn = conn.as_any().downcast_ref().expect("dtls conn");
            let certs = conn.connection_state().await.peer_certificates;
            let cert = certs.first()?;
            let fingerprint = crypto::generate_fingerprint(cert);
            Some(fingerprint)
        } else {
            None
        }
    }
}

impl Stream for LanMouseListener {
    type Item = ListenEvent;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.listen_rx.poll_next_unpin(cx)
    }
}

/// The first 8 bytes of the peer's certificate fingerprint. Unlike its address,
/// this identifies the peer across reconnects and restarts, so backends can
/// expose it, e.g. in device names.
fn emulation_handle(fingerprint: &str) -> EmulationHandle {
    fingerprint
        .chars()
        .filter_map(|c| c.to_digit(16))
        .take(16)
        .fold(0, |handle, digit| handle << 4 | u64::from(digit))
}

async fn read_loop(
    conns: Rc<AsyncMutex<Vec<(SocketAddr, ArcConn)>>>,
    addr: SocketAddr,
    handle: EmulationHandle,
    conn: ArcConn,
    dtls_tx: Sender<ListenEvent>,
) -> Result<(), Error> {
    while let Ok(buf) = recv_datagram(&*conn).await {
        match buf.try_into() {
            Ok(event) => {
                let msg = ListenEvent::Msg {
                    event,
                    addr,
                    handle,
                };
                // the listener was terminated
                if dtls_tx.send(msg).is_err() {
                    log::debug!("no longer receiving events from {addr}");
                    return Ok(());
                }
            }
            Err(e) => {
                // Skip the malformed/unknown datagram and keep
                // listening. Each DTLS recv returns one full
                // datagram, so a parse error here can't desync a
                // stream; the next call gets a fresh, framed
                // message. This makes the protocol forward-
                // compatible: a peer running a newer Lan Mouse
                // version can introduce additional event types
                // and old peers will simply ignore them rather
                // than dropping the connection.
                log::debug!("ignoring undecodable event from {addr}: {e}");
            }
        }
    }
    log::info!("dtls client disconnected {addr:?}");
    let mut conns = conns.lock().await;
    // the peer may already be connected again from the same address
    conns.retain(|(_, c)| !Arc::ptr_eq(c, &conn));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc_util::conn::conn_pipe::pipe;

    #[tokio::test]
    async fn eof_does_not_replay_input_or_remove_a_replacement_connection() {
        let (old, peer) = pipe();
        let old: ArcConn = Arc::new(old);
        let (replacement, _replacement_peer) = pipe();
        let replacement: ArcConn = Arc::new(replacement);
        let addr = "127.0.0.1:4242".parse().unwrap();
        let conns = Rc::new(AsyncMutex::new(vec![
            (addr, old.clone()),
            (addr, replacement.clone()),
        ]));
        let (tx, mut rx) = channel();
        let (data, len) = ProtoEvent::Leave(7).into();
        peer.send(&data[..len]).await.unwrap();
        peer.send(&[]).await.unwrap();
        let read_loop = read_loop(conns.clone(), addr, 0, old, tx);
        tokio::time::timeout(Duration::from_secs(1), read_loop)
            .await
            .expect("EOF did not stop the reader")
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(ListenEvent::Msg {
                event: ProtoEvent::Leave(7),
                ..
            })
        ));
        assert!(rx.recv().await.is_none(), "EOF replayed the last event");
        let conns = conns.lock().await;
        assert_eq!(conns.len(), 1);
        assert!(Arc::ptr_eq(&conns[0].1, &replacement));
    }

    #[test]
    fn emulation_handle_is_the_fingerprint_prefix() {
        let fingerprint = crypto::generate_fingerprint(b"certificate");
        let handle = format!("{:016x}", emulation_handle(&fingerprint));
        assert!(fingerprint.replace(':', "").starts_with(&handle));
    }

    #[tokio::test]
    async fn receiving_after_termination_does_not_panic() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let conn = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = peer.local_addr().unwrap();
        conn.connect(addr).await.unwrap();
        peer.connect(conn.local_addr().unwrap()).await.unwrap();

        // like `LanMouseListener::terminate()`
        let (mut tx, _rx) = channel();
        let read_loop = read_loop(Default::default(), addr, 0, Arc::new(conn), tx.clone());
        tx.close();
        let (ping, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
        peer.send(&ping[..len]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), read_loop)
            .await
            .expect("still receiving")
            .unwrap();
    }
}
