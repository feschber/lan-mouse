//! The network test runs only through peers.sh in an empty network namespace.
use super::{CONNECTED, IDLE};
use crate::{
    client::ClientManager,
    connect::{LanMouseConnection, LanMouseConnectionError},
    crypto::certificate_fingerprint,
};
use futures::StreamExt;
use input_emulation::{Backend, InputEmulation};
use input_event::{Event, KeyboardEvent};
use lan_mouse_ipc::{FrontendEvent, connect_async};
use lan_mouse_proto::ProtoEvent;
use std::{fs, net::Ipv4Addr, time::Duration};
use tokio::{net::UnixDatagram, process::Command, task::LocalSet, time::timeout};
use webrtc_dtls::crypto::Certificate;

#[tokio::test]
async fn dummy_teardown_clears_held_keys_for_each_handle() {
    let mut emulator = InputEmulation::new(Some(Backend::Dummy)).await.unwrap();
    for handle in [1, 2] {
        emulator.create(handle).await;
        let key = Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: 29,
            state: 1,
        });
        emulator.consume(key, handle).await.unwrap();
        assert!(emulator.has_pressed_keys(handle));
    }
    emulator.destroy(1).await;
    assert!(!emulator.has_pressed_keys(1));
    assert!(emulator.has_pressed_keys(2));
    emulator.terminate().await;
    assert!(!emulator.has_pressed_keys(2));
}

async fn message(listener: &UnixDatagram, expected: &str) {
    let mut bytes = [0; 128];
    let n = timeout(Duration::from_secs(8), listener.recv(&mut bytes))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected}"))
        .unwrap();
    assert_eq!(std::str::from_utf8(&bytes[..n]).unwrap(), expected);
}

async fn connect(cert: Certificate) -> LanMouseConnection {
    let clients = ClientManager::default();
    let handle = clients.add_client();
    clients.set_fix_ips(handle, vec![Ipv4Addr::LOCALHOST.into()]);
    clients.activate_client(handle);
    let conn = LanMouseConnection::new(cert, clients);
    // The first send initiates the daemon's normal asynchronous handshake.
    assert!(matches!(
        conn.send(ProtoEvent::Ping, handle).await,
        Err(LanMouseConnectionError::NotConnected)
    ));
    conn
}

#[tokio::test]
#[ignore = "requires the isolated network, runtime and dummy daemon in contrib/omarchy/tests/peers.sh"]
async fn authenticated_loopback() {
    assert_eq!(
        std::env::var("NOTIFY_SOCKET").as_deref(),
        Ok("/tmp/outgoing")
    );
    let incoming = UnixDatagram::bind("/tmp/incoming").unwrap();
    let outgoing = UnixDatagram::bind("/tmp/outgoing").unwrap();
    let cert = Certificate::generate_self_signed(vec!["fixture".into()]).unwrap();
    let fingerprint = certificate_fingerprint(&cert);
    let config = format!("[authorized_fingerprints]\n\"{fingerprint}\" = \"fixture\"\n");
    fs::write("/tmp/config.toml", &config).unwrap();
    let mut daemon = Command::new("/fixture/lan-mouse")
        .args([
            "--config",
            "/tmp/config.toml",
            "--capture-backend",
            "dummy",
            "--emulation-backend",
            "dummy",
            "daemon",
        ])
        .env("NOTIFY_SOCKET", "/tmp/incoming")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    message(&incoming, &format!("READY=1\nSTATUS={IDLE}")).await;
    let (mut events, _requests) = connect_async(Some(Duration::from_secs(1))).await.unwrap();

    let local = LocalSet::new();
    local
        .run_until(async {
            let unknown = Certificate::generate_self_signed(vec!["unknown".into()]).unwrap();
            let rejected = certificate_fingerprint(&unknown);
            let _bad = connect(unknown).await;
            timeout(Duration::from_secs(6), async {
                loop {
                    if let FrontendEvent::ConnectionAttempt { fingerprint } =
                        events.next().await.unwrap().unwrap()
                    {
                        assert_eq!(fingerprint, rejected);
                        break;
                    }
                }
            })
            .await
            .expect("untrusted peer did not require approval");
            assert!(incoming.try_recv(&mut [0; 128]).is_err());
            assert!(outgoing.try_recv(&mut [0; 128]).is_err());

            let _first = connect(cert.clone()).await;
            message(&outgoing, &format!("STATUS={CONNECTED}")).await;
            message(&incoming, &format!("STATUS={CONNECTED}")).await;
            let _second = connect(cert).await;
            timeout(Duration::from_secs(6), async {
                let mut accepted = 0;
                while accepted < 2 {
                    if let FrontendEvent::DeviceConnected {
                        fingerprint: fp, ..
                    } = events.next().await.unwrap().unwrap()
                    {
                        assert_eq!(fp, fingerprint);
                        accepted += 1;
                    }
                }
            })
            .await
            .unwrap();
        })
        .await;

    // Abruptly losing both clients must produce a single idle transition on
    // each side. The receiver uses the daemon's existing liveness timeout.
    drop(local);
    message(&outgoing, &format!("STATUS={IDLE}")).await;
    message(&incoming, &format!("STATUS={IDLE}")).await;
    assert!(
        Command::new("/usr/bin/kill")
            .arg("-INT")
            .arg(daemon.id().unwrap().to_string())
            .status()
            .await
            .unwrap()
            .success()
    );
    assert!(
        timeout(Duration::from_secs(3), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!lan_mouse_ipc::default_socket_path().unwrap().exists());
    assert_eq!(fs::read_to_string("/tmp/config.toml").unwrap(), config);
}
