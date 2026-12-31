use std::{
    collections::HashSet,
    error::Error,
    future::Future,
    sync::{Arc, Mutex},
};

use input_event::Event;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    Backend, EmulationError, EmulationHandle, InputEmulation, InputEmulationError, WindowIdentifier,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EmulationProxyEvent {
    /// input emulation is now available, using the given backend
    Enabled(Backend),
    /// input emulation is no longer available
    Disabled,
    /// The backend could not be created or failed, with the reason.
    /// Sent after [`EmulationProxyEvent::Disabled`] if input emulation was available.
    Failed(String),
}

/// Facade for an [`InputEmulation`] that may not be available, e.g. because
/// the user denied the request or the backend failed.
///
/// Clients can be created and removed at any time. They are remembered while
/// emulation is unavailable, input is discarded. Errors disable the emulation
/// until [`InputEmulationProxy::reenable`] or [`InputEmulationProxy::set_backend`]
/// is called.
///
/// The emulation runs in its own task, so that a slow backend does not block
/// the caller. The task terminates the backend when the proxy is terminated or
/// dropped. Must be created within a [`tokio::task::LocalSet`].
pub struct InputEmulationProxy {
    /// updated by [`InputEmulationProxy::event`]
    enabled: bool,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationProxyEvent>,
    task: JoinHandle<()>,
    cancellation_token: CancellationToken,
    _cancel_on_drop: DropGuard,
}

enum ProxyRequest {
    Create(EmulationHandle),
    Input(Event, EmulationHandle),
    Remove(EmulationHandle),
    Reenable,
    SetBackend(Option<Backend>),
}

impl InputEmulationProxy {
    /// Creates a new proxy and requests input emulation,
    /// once `notify_startup` is cancelled (immediately if it is `None`).
    pub fn new(
        backend: Option<Backend>,
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        Self::spawn(backend, notify_startup, move |backend| {
            InputEmulation::new(backend, window_id.clone())
        })
    }

    fn spawn<F, Fut, E>(
        backend: Option<Backend>,
        notify_startup: Option<CancellationToken>,
        new_emulation: F,
    ) -> Self
    where
        F: FnMut(Option<Backend>) -> Fut + 'static,
        Fut: Future<Output = Result<InputEmulation, E>> + 'static,
        E: Into<InputEmulationError> + 'static,
    {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let task = ProxyTask {
            new_emulation,
            backend,
            restart: false,
            cancellation_token: cancellation_token.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
        };
        Self {
            enabled: false,
            request_tx,
            event_rx,
            task: spawn_local(task.run(notify_startup)),
            _cancel_on_drop: cancellation_token.clone().drop_guard(),
            cancellation_token,
        }
    }

    /// Next event. This method is cancel safe.
    pub async fn event(&mut self) -> EmulationProxyEvent {
        let Some(event) = self.event_rx.recv().await else {
            // terminated -> there are no more events
            return std::future::pending().await;
        };
        self.enabled = matches!(event, EmulationProxyEvent::Enabled(_));
        event
    }

    /// whether input emulation is currently available,
    /// according to the last [`InputEmulationProxy::event`]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// create a new client with the given handle
    pub fn create(&self, handle: EmulationHandle) {
        self.request(ProxyRequest::Create(handle));
    }

    /// emulate `event`, discarded if emulation is disabled
    pub fn consume(&self, event: Event, handle: EmulationHandle) {
        if self.enabled {
            self.request(ProxyRequest::Input(event, handle));
        }
    }

    /// remove the client with the given handle, releasing everything it holds
    pub fn remove(&self, handle: EmulationHandle) {
        self.request(ProxyRequest::Remove(handle));
    }

    /// request input emulation again, if it is disabled
    pub fn reenable(&self) {
        self.request(ProxyRequest::Reenable);
    }

    /// Switch to the given backend, or choose one automatically if it is `None`.
    /// Requests input emulation again, if it is disabled.
    pub fn set_backend(&self, backend: Option<Backend>) {
        self.request(ProxyRequest::SetBackend(backend));
    }

    /// terminate the input emulation, releasing everything that is held
    pub async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        if !self.task.is_finished() {
            if let Err(e) = (&mut self.task).await {
                log::warn!("{e}");
            }
        }
    }

    fn request(&self, request: ProxyRequest) {
        // only fails if the emulation was terminated
        let _ = self.request_tx.send(request);
    }
}

struct ProxyTask<F> {
    new_emulation: F,
    /// backend to use, chosen automatically if `None`
    backend: Option<Backend>,
    /// the backend was changed => start again without waiting for a request
    restart: bool,
    cancellation_token: CancellationToken,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationProxyEvent>,
    /// clients to create when emulation is enabled
    handles: HashSet<EmulationHandle>,
}

impl<F, Fut, E> ProxyTask<F>
where
    F: FnMut(Option<Backend>) -> Fut,
    Fut: Future<Output = Result<InputEmulation, E>>,
    E: Into<InputEmulationError>,
{
    async fn run(mut self, notify_startup: Option<CancellationToken>) {
        if let Some(startup) = notify_startup {
            while self.wait_for(startup.cancelled()).await.is_none() {
                if self.cancellation_token.is_cancelled() {
                    return;
                }
                // the backend was changed, which has no effect yet
                self.restart = false;
            }
        }
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
                // the outer error only tells whether creating or using the backend failed
                let reason = e.source().map_or(e.to_string(), |e| e.to_string());
                self.send_event(EmulationProxyEvent::Failed(reason));
            }
            // wait for reenable request
            while !self.restart {
                match self.next_request().await {
                    Some(ProxyRequest::Reenable) => break,
                    Some(ProxyRequest::SetBackend(backend)) => {
                        self.backend = backend;
                        break;
                    }
                    Some(request) => self.handle_while_disabled(request),
                    None => return,
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        self.restart = false;
        let new_emulation = (self.new_emulation)(self.backend);
        let mut emulation = match self.wait_for(new_emulation).await {
            Some(emulation) => emulation.map_err(Into::into)?,
            None => return Ok(()),
        };
        self.send_event(EmulationProxyEvent::Enabled(emulation.backend()));
        let result = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        self.send_event(EmulationProxyEvent::Disabled);
        Ok(result?)
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), EmulationError> {
        for &handle in &self.handles {
            emulation.create(handle).await;
        }
        while let Some(request) = self.next_request().await {
            match request {
                ProxyRequest::Create(handle) => {
                    self.handles.insert(handle);
                    emulation.create(handle).await;
                }
                ProxyRequest::Input(event, handle) => {
                    // the client may have been removed in the meantime
                    if self.handles.insert(handle) {
                        emulation.create(handle).await;
                    }
                    emulation.consume(event, handle).await?;
                }
                ProxyRequest::Remove(handle) => {
                    // destroying a client resets the modifiers, even if it is unknown
                    if self.handles.remove(&handle) {
                        emulation.destroy(handle).await;
                    }
                }
                ProxyRequest::Reenable => { /* already active */ }
                ProxyRequest::SetBackend(backend) => {
                    self.change_backend(backend);
                    if self.restart {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Waits for `future` while handling requests.
    /// Returns `None` if the proxy is terminated or the backend is changed in the
    /// meantime, e.g. while the user is still being asked for permission.
    async fn wait_for<T>(&mut self, future: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(future);
        while !self.restart {
            tokio::select! {
                result = &mut future => return Some(result),
                request = self.next_request() => self.handle_while_disabled(request?),
            }
        }
        None
    }

    fn change_backend(&mut self, backend: Option<Backend>) {
        if self.backend != backend {
            self.backend = backend;
            self.restart = true;
        }
    }

    fn handle_while_disabled(&mut self, request: ProxyRequest) {
        match request {
            ProxyRequest::Create(handle) => {
                self.handles.insert(handle);
            }
            ProxyRequest::Remove(handle) => {
                self.handles.remove(&handle);
            }
            ProxyRequest::Input(..) => { /* emulation inactive => ignore */ }
            ProxyRequest::Reenable => { /* already requested */ }
            ProxyRequest::SetBackend(backend) => self.change_backend(backend),
        }
    }

    /// next request or `None` if the proxy is terminated or dropped
    async fn next_request(&mut self) -> Option<ProxyRequest> {
        tokio::select! {
            request = self.request_rx.recv() => request,
            _ = self.cancellation_token.cancelled() => None,
        }
    }

    fn send_event(&self, event: EmulationProxyEvent) {
        // only fails if the proxy was dropped
        let _ = self.event_tx.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Emulation, EmulationCreationError};
    use async_trait::async_trait;
    use input_event::{KeyboardEvent, PointerEvent};
    use std::time::Duration;
    use tokio::{task::LocalSet, time::timeout};

    const ENABLED: EmulationProxyEvent = EmulationProxyEvent::Enabled(Backend::Dummy);

    const INPUT: Event = Event::Pointer(PointerEvent::Motion {
        time: 0,
        dx: 1.,
        dy: 0.,
    });

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Call {
        Create(EmulationHandle),
        ResetModifiers(EmulationHandle),
        Destroy(EmulationHandle),
        Terminate,
    }

    /// records calls, fails on any input except modifiers
    struct FailingEmulation(Arc<Mutex<Vec<Call>>>);

    impl FailingEmulation {
        fn record(&self, call: Call) {
            self.0.lock().unwrap().push(call);
        }
    }

    #[async_trait]
    impl Emulation for FailingEmulation {
        async fn consume(
            &mut self,
            event: Event,
            handle: EmulationHandle,
        ) -> Result<(), EmulationError> {
            match event {
                // sent when a client is destroyed
                Event::Keyboard(KeyboardEvent::Modifiers { .. }) => {
                    self.record(Call::ResetModifiers(handle));
                    Ok(())
                }
                _ => Err(EmulationError::EndOfStream),
            }
        }
        async fn create(&mut self, handle: EmulationHandle) {
            self.record(Call::Create(handle));
        }
        async fn destroy(&mut self, handle: EmulationHandle) {
            self.record(Call::Destroy(handle));
        }
        async fn terminate(&mut self) {
            tokio::task::yield_now().await;
            self.record(Call::Terminate);
        }
    }

    /// proxy that uses a new [`FailingEmulation`] whenever it is enabled
    fn proxy() -> (InputEmulationProxy, Arc<Mutex<Vec<Call>>>) {
        let calls = Arc::new(Mutex::new(vec![]));
        let recorded = calls.clone();
        let proxy = InputEmulationProxy::spawn(None, None, move |_| {
            let emulation = InputEmulation {
                emulation: Box::new(FailingEmulation(calls.clone())),
                backend: Backend::Dummy,
                handles: Default::default(),
                pressed: Default::default(),
            };
            async move { Ok::<_, EmulationCreationError>(emulation) }
        });
        (proxy, recorded)
    }

    fn take(calls: &Mutex<Vec<Call>>) -> Vec<Call> {
        std::mem::take(&mut calls.lock().unwrap())
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    async fn local<F: Future>(test: F) -> F::Output {
        LocalSet::new().run_until(test).await
    }

    #[tokio::test]
    async fn waits_for_startup() {
        local(async {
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
            assert_eq!(proxy.event().await, ENABLED);
            assert!(proxy.is_enabled());
            proxy.terminate().await;
            assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
            assert!(!proxy.is_enabled());
            // must not panic
            proxy.create(1);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn terminates_while_waiting_for_startup() {
        local(async {
            let startup = Some(CancellationToken::new());
            let mut proxy =
                InputEmulationProxy::new(Some(Backend::Dummy), Default::default(), startup);
            timeout(Duration::from_secs(1), proxy.terminate())
                .await
                .expect("terminated");
        })
        .await
    }

    #[tokio::test]
    async fn clients_are_remembered_while_disabled() {
        local(async {
            let (mut proxy, calls) = proxy();
            proxy.create(1);
            proxy.create(2);
            assert_eq!(proxy.event().await, ENABLED);
            proxy.consume(INPUT, 1);
            assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
            assert_eq!(take(&calls).last(), Some(&Call::Terminate));
            let reason = EmulationError::EndOfStream.to_string();
            assert_eq!(proxy.event().await, EmulationProxyEvent::Failed(reason));

            proxy.remove(1);
            proxy.remove(2);
            proxy.create(3);
            proxy.reenable();
            assert_eq!(proxy.event().await, ENABLED);
            settle().await;
            assert_eq!(take(&calls), [Call::Create(3)]);
            proxy.terminate().await;
            let destroyed = [Call::ResetModifiers(3), Call::Destroy(3)];
            assert_eq!(take(&calls), [&destroyed[..], &[Call::Terminate]].concat());
        })
        .await
    }

    #[tokio::test]
    async fn removing_an_unknown_client_does_nothing() {
        local(async {
            let (mut proxy, calls) = proxy();
            assert_eq!(proxy.event().await, ENABLED);
            proxy.remove(1);
            settle().await;
            assert_eq!(take(&calls), []);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn terminates_right_after_reenable() {
        // the order in which the task notices both is random
        for _ in 0..50 {
            local(async {
                let (mut proxy, calls) = proxy();
                proxy.create(1);
                assert_eq!(proxy.event().await, ENABLED);
                proxy.consume(INPUT, 1);
                assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
                take(&calls);

                proxy.reenable();
                timeout(Duration::from_secs(1), proxy.terminate())
                    .await
                    .expect("terminated");
                assert!(matches!(take(&calls).last(), None | Some(Call::Terminate)));
            })
            .await
        }
    }

    #[tokio::test]
    async fn dropping_the_proxy_terminates_the_backend() {
        local(async {
            let (mut proxy, calls) = proxy();
            assert_eq!(proxy.event().await, ENABLED);
            drop(proxy);
            settle().await;
            assert_eq!(take(&calls), [Call::Terminate]);
        })
        .await
    }

    #[tokio::test]
    async fn changing_the_backend_restarts_the_emulation() {
        local(async {
            let (mut proxy, calls) = proxy();
            proxy.create(1);
            assert_eq!(proxy.event().await, ENABLED);
            settle().await;
            take(&calls);

            proxy.set_backend(Some(Backend::Dummy));
            assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
            assert_eq!(proxy.event().await, ENABLED);
            settle().await;
            // the old backend is terminated first, the client is remembered
            let expected = [
                Call::ResetModifiers(1),
                Call::Destroy(1),
                Call::Terminate,
                Call::Create(1),
            ];
            assert_eq!(take(&calls), expected);

            // not a change
            proxy.set_backend(Some(Backend::Dummy));
            settle().await;
            assert_eq!(take(&calls), []);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn backend_can_be_changed_while_another_one_is_pending() {
        local(async {
            // e.g. waiting for the user to respond to a dialog
            let mut proxy = InputEmulationProxy::spawn(None, None, |backend| async move {
                if backend.is_none() {
                    std::future::pending::<()>().await;
                }
                InputEmulation::new(backend, Default::default()).await
            });
            settle().await;
            proxy.set_backend(Some(Backend::Dummy));
            let event = timeout(Duration::from_secs(1), proxy.event()).await;
            assert_eq!(event, Ok(ENABLED));
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn changing_the_backend_does_not_skip_waiting_for_startup() {
        local(async {
            let startup = CancellationToken::new();
            let window_id = Default::default();
            let mut proxy = InputEmulationProxy::new(None, window_id, Some(startup.clone()));
            settle().await;
            proxy.set_backend(Some(Backend::Dummy));
            let wait = timeout(Duration::from_millis(20), proxy.event()).await;
            assert!(wait.is_err());
            startup.cancel();
            assert_eq!(proxy.event().await, ENABLED);
            proxy.terminate().await;
        })
        .await
    }
}
