use std::{
    cell::Cell,
    collections::HashSet,
    rc::Rc,
    sync::{Arc, Mutex},
};

use input_event::Event;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::{Backend, EmulationHandle, InputEmulation, InputEmulationError, WindowIdentifier};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmulationProxyEvent {
    /// input emulation is now available
    Enabled,
    /// input emulation is no longer available
    Disabled,
}

/// Facade for an [`InputEmulation`] that may not be available, e.g. because
/// the user denied the request or the backend failed.
///
/// Input is discarded while emulation is disabled. Errors disable the
/// emulation until [`InputEmulationProxy::reenable`] is called.
///
/// The emulation runs in its own task, so that a slow backend does not block
/// the caller. Must be created within a [`tokio::task::LocalSet`].
pub struct InputEmulationProxy {
    /// updated by [`InputEmulationProxy::event`]
    enabled: bool,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationProxyEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Create(EmulationHandle),
    Input(Event, EmulationHandle),
    Remove(EmulationHandle),
    Terminate,
    Reenable,
}

impl InputEmulationProxy {
    /// Creates a new proxy and requests input emulation,
    /// once `notify_startup` is cancelled (immediately if it is `None`).
    pub fn new(
        backend: Option<Backend>,
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let exit_requested = Rc::new(Cell::new(false));
        let emulation_task = EmulationTask {
            backend,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            window_id,
            notify_startup,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            enabled: false,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    /// Next event. This method is cancel safe.
    pub async fn event(&mut self) -> EmulationProxyEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        self.enabled = event == EmulationProxyEvent::Enabled;
        event
    }

    /// whether input emulation is currently available,
    /// according to the last [`InputEmulationProxy::event`]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// create a new client with the given handle
    pub fn create(&self, handle: EmulationHandle) {
        self.request_tx
            .send(ProxyRequest::Create(handle))
            .expect("channel closed");
    }

    /// emulate `event`, discarded if emulation is disabled
    pub fn consume(&self, event: Event, handle: EmulationHandle) {
        // ignore events if emulation is currently disabled
        if self.enabled {
            self.request_tx
                .send(ProxyRequest::Input(event, handle))
                .expect("channel closed");
        }
    }

    /// remove the client with the given handle, releasing everything it holds
    pub fn remove(&self, handle: EmulationHandle) {
        self.request_tx
            .send(ProxyRequest::Remove(handle))
            .expect("channel closed");
    }

    /// request input emulation again, if it is disabled
    pub fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .expect("channel closed");
    }

    /// terminate the input emulation
    pub async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .expect("channel closed");
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<Backend>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationProxyEvent>,
    handles: HashSet<EmulationHandle>,
    window_id: Arc<Mutex<Option<WindowIdentifier>>>,
    notify_startup: Option<CancellationToken>,
}

impl EmulationTask {
    async fn run(mut self) {
        if let Some(startup) = self.notify_startup.clone() {
            tokio::select! {
                _ = startup.cancelled() => {}
                // emulation is not active yet -> other requests are ignored
                _ = wait_for_termination(&mut self.request_rx) => return,
            }
        }
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
            }
            if self.exit_requested.get() {
                break;
            }
            // wait for reenable request
            loop {
                match self.request_rx.recv().await.expect("channel closed") {
                    ProxyRequest::Reenable => break,
                    ProxyRequest::Terminate => return,
                    ProxyRequest::Create(..) => { /* created on first input */ }
                    ProxyRequest::Input(..) => { /* emulation inactive => ignore */ }
                    ProxyRequest::Remove(..) => { /* emulation inactive => ignore */ }
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend, self.window_id.clone()) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationProxyEvent::Enabled,
            EmulationProxyEvent::Disabled,
        );

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        let res = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in &self.handles {
            tokio::select! {
                _ = emulation.create(*handle) => {},
                _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    ProxyRequest::Create(handle) => {
                        if self.handles.insert(handle) {
                            emulation.create(handle).await;
                        }
                    }
                    ProxyRequest::Input(event, handle) => {
                        if self.handles.insert(handle) {
                            emulation.create(handle).await;
                        }
                        emulation.consume(event, handle).await?;
                    },
                    ProxyRequest::Remove(handle) => {
                        if self.handles.remove(&handle) {
                            emulation.destroy(handle).await;
                        }
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable => continue,
                },
            }
        }
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await.expect("channel closed") {
            ProxyRequest::Terminate => return,
            ProxyRequest::Create(_) => continue,
            ProxyRequest::Input(_, _) => continue,
            ProxyRequest::Remove(_) => continue,
            ProxyRequest::Reenable => continue,
        }
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{task::LocalSet, time::timeout};

    #[tokio::test]
    async fn waits_for_startup() {
        let test = async {
            let startup = CancellationToken::new();
            let mut proxy = InputEmulationProxy::new(
                Some(Backend::Dummy),
                Default::default(),
                Some(startup.clone()),
            );
            let wait = timeout(Duration::from_millis(20), proxy.event()).await;
            assert!(wait.is_err());
            assert!(!proxy.is_enabled());

            startup.cancel();
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            assert!(proxy.is_enabled());
            proxy.terminate().await;
            assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
            assert!(!proxy.is_enabled());
        };
        LocalSet::new().run_until(test).await;
    }

    #[tokio::test]
    async fn terminates_while_waiting_for_startup() {
        let test = async {
            let startup = Some(CancellationToken::new());
            let mut proxy =
                InputEmulationProxy::new(Some(Backend::Dummy), Default::default(), startup);
            timeout(Duration::from_secs(1), proxy.terminate())
                .await
                .expect("terminated");
        };
        LocalSet::new().run_until(test).await;
    }
}
