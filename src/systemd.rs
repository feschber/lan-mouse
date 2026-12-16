//! Process-wide readiness and peer presence for the optional systemd user unit.
//! No addresses, peer identities, or input events leave the daemon here.
use std::{
    env, io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    },
    sync::atomic::{AtomicUsize, Ordering},
};

/// The two recognized values of systemd's Service.StatusText property.
pub const IDLE: &str = "Ready, no peers connected";
pub const CONNECTED: &str = "Peer connected";

static CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn ready() {
    let status = if CONNECTIONS.load(Ordering::Relaxed) == 0 {
        IDLE
    } else {
        CONNECTED
    };
    notify(&format!("READY=1\nSTATUS={status}"));
}

// A guard lives for an outgoing DTLS receive loop or an incoming peer's
// existing liveness window. Both run on the daemon's single local executor.
// Multiple connections (including both directions) still mean one active icon.
pub(crate) struct Connection(());

impl Connection {
    pub(crate) fn open() -> Self {
        if CONNECTIONS.fetch_add(1, Ordering::Relaxed) == 0 {
            notify(&format!("STATUS={CONNECTED}"));
        }
        Self(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if CONNECTIONS.fetch_sub(1, Ordering::Relaxed) == 1 {
            notify(&format!("STATUS={IDLE}"));
        }
    }
}

fn notify(message: &str) {
    let Some(path) = env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    if let Err(error) = send(path.as_bytes(), message) {
        log::warn!("could not notify the service manager: {error}");
    }
}

fn send(path: &[u8], message: &str) -> io::Result<()> {
    let addr = match path {
        [b'@', name @ ..] => SocketAddr::from_abstract_name(name)?,
        [b'/', ..] => SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(path))?,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid NOTIFY_SOCKET",
            ));
        }
    };
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    socket.send_to_addr(message.as_bytes(), &addr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_abstract_notification_sockets() {
        let addr =
            SocketAddr::from_abstract_name(format!("lan-mouse-{}", std::process::id())).unwrap();
        let listener = UnixDatagram::bind_addr(&addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut path = vec![b'@'];
        path.extend_from_slice(addr.as_abstract_name().unwrap());
        send(&path, "READY=1").unwrap();
        let mut message = [0; 128];
        let len = listener.recv(&mut message).unwrap();
        assert_eq!(&message[..len], b"READY=1");
        assert!(send(b"relative", "READY=1").is_err());
    }
}

#[cfg(test)]
#[path = "../contrib/omarchy/tests/peers.rs"]
mod peers;
