//! Avoids requests to the user while the desktop is locked.
//!
//! GNOME ends the portal sessions for input capture and emulation when the desktop
//! locks. If a new one is requested right away, it can fail, or its permission
//! dialog can not be answered and may get lost.

use std::{pin::pin, sync::Arc, time::Duration};

use ashpd::{
    desktop::{
        Session,
        inhibit::{InhibitProxy, SessionState},
    },
    zbus,
};
use futures::{Future, Stream, StreamExt, stream::BoxStream};

/// how long the portal may take to report whether the desktop is locked
const INITIAL_STATE_TIMEOUT: Duration = Duration::from_secs(2);

/// Waits until the desktop is unlocked, then runs `request`. Returns `None` if
/// the desktop is locked before it completes. Requests to the portal are only
/// withdrawn once their connection is closed.
///
/// If the portal does not report the lock state, `request` runs immediately.
pub async fn while_unlocked<T>(request: impl Future<Output = T>) -> Option<T> {
    match Monitor::new().await {
        Ok(monitor) => {
            let Monitor { states, session } = monitor;
            let result = run_while_unlocked(states, request).await;
            if let Err(e) = session.close().await {
                log::debug!("failed to close session state monitor: {e}");
            }
            result
        }
        Err(e) => {
            // not implemented by every desktop portal
            log::warn!("could not monitor desktop lock state: {e}");
            Some(request.await)
        }
    }
}

/// Monitoring does not inhibit locking. Uses a private connection, so that the
/// portal also ends it when it is dropped.
struct Monitor {
    /// whether the desktop is locked, starting with the current state
    states: BoxStream<'static, bool>,
    session: Arc<Session<InhibitProxy>>,
}

impl Monitor {
    async fn new() -> Result<Self, ashpd::Error> {
        let connection = zbus::Connection::session().await?;
        let proxy = Arc::new(InhibitProxy::with_connection(connection).await?);
        // subscribe before creating the monitor so that its initial state is not lost
        let states = proxy.receive_state_changed().await?;
        let session = Arc::new(proxy.create_monitor(None, Default::default()).await?);
        let monitor = session.clone();
        let states = states.then(move |state| {
            let (proxy, monitor) = (proxy.clone(), monitor.clone());
            async move {
                if state.session_state() == SessionState::QueryEnd {
                    // logging out waits for this
                    if let Err(e) = proxy.query_end_response(&monitor).await {
                        log::debug!("failed to acknowledge the end of the session: {e}");
                    }
                }
                state.screensaver_active()
            }
        });
        Ok(Self {
            states: states.boxed(),
            session,
        })
    }
}

async fn run_while_unlocked<T>(
    states: impl Stream<Item = bool>,
    request: impl Future<Output = T>,
) -> Option<T> {
    let mut states = pin!(states);
    let mut locked = tokio::time::timeout(INITIAL_STATE_TIMEOUT, states.next())
        .await
        .unwrap_or_default();
    if locked == Some(true) {
        log::info!("waiting for desktop unlock");
    }
    while locked == Some(true) {
        locked = states.next().await;
    }
    // The devices of the previous session may be removed before the desktop is
    // reported as locked, so this can still happen now.
    let locked = async {
        while let Some(locked) = states.next().await {
            if locked {
                return;
            }
        }
        std::future::pending().await
    };
    tokio::select! {
        biased;
        result = request => Some(result),
        _ = locked => {
            log::info!("desktop locked, withdrawing the pending request");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt, channel::mpsc::unbounded, future::pending, stream};
    use std::cell::Cell;

    #[tokio::test]
    async fn request_waits_for_unlock() {
        let (tx, states) = unbounded();
        let requested = Cell::new(false);
        let mut result = pin!(run_while_unlocked(states, async { requested.set(true) }));
        for locked in [true, true] {
            tx.unbounded_send(locked).unwrap();
            assert!(result.as_mut().now_or_never().is_none());
            assert!(!requested.get());
        }
        tx.unbounded_send(false).unwrap();
        assert_eq!(result.now_or_never(), Some(Some(())));
    }

    #[tokio::test]
    async fn pending_request_is_withdrawn_when_the_desktop_locks() {
        let (tx, states) = unbounded();
        let mut result = pin!(run_while_unlocked(states, pending::<()>()));
        // the state may be reported again, e.g. if the session is about to end
        for locked in [false, false] {
            tx.unbounded_send(locked).unwrap();
            assert!(result.as_mut().now_or_never().is_none());
        }
        tx.unbounded_send(true).unwrap();
        assert_eq!(result.now_or_never(), Some(None));
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_state_does_not_prevent_requests() {
        // never reported
        assert_eq!(
            run_while_unlocked(stream::pending(), async {}).await,
            Some(())
        );
        // monitoring ended
        for states in [vec![], vec![true], vec![false]] {
            let request = tokio::time::sleep(Duration::from_secs(60));
            assert_eq!(
                run_while_unlocked(stream::iter(states), request).await,
                Some(())
            );
        }
    }
}
