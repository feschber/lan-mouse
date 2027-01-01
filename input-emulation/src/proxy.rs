use std::{
    collections::HashSet,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use input_event::Event;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    Backend, EmulationError, EmulationHandle, InputEmulation, InputEmulationError, WindowIdentifier,
};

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
/// Clients can be created and removed at any time. They are remembered while
/// emulation is unavailable, input is discarded. A lost session is recreated
/// automatically. Other errors, including a denied request, disable the emulation
/// until [`InputEmulationProxy::reenable`] is called.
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
}

impl InputEmulationProxy {
    /// Creates a new proxy and requests input emulation,
    /// once `notify_startup` is cancelled (immediately if it is `None`).
    pub fn new(
        backend: Option<Backend>,
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        Self::spawn(notify_startup, move || {
            InputEmulation::new(backend, window_id.clone())
        })
    }

    fn spawn<F, Fut, E>(notify_startup: Option<CancellationToken>, new_emulation: F) -> Self
    where
        F: FnMut() -> Fut + 'static,
        Fut: Future<Output = Result<InputEmulation, E>> + 'static,
        E: Into<InputEmulationError> + 'static,
    {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let task = ProxyTask {
            new_emulation,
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

    /// Request input emulation again, if it is disabled. This also replaces a
    /// request that is still pending, e.g. because its dialog was missed.
    pub fn reenable(&self) {
        self.request(ProxyRequest::Reenable);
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

/// delay before a lost session is recreated
const RECOVERY_DELAY: Duration = Duration::from_secs(1);

struct ProxyTask<F> {
    new_emulation: F,
    cancellation_token: CancellationToken,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationProxyEvent>,
    /// clients to create when emulation is enabled
    handles: HashSet<EmulationHandle>,
}

impl<F, Fut, E> ProxyTask<F>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<InputEmulation, E>>,
    E: Into<InputEmulationError>,
{
    async fn run(mut self, notify_startup: Option<CancellationToken>) {
        if let Some(startup) = notify_startup {
            tokio::select! {
                _ = startup.cancelled() => {}
                // not requested yet => nothing to reenable
                _ = async { while self.wait_for_reenable().await {} } => return,
            }
        }
        // `do_emulation` only succeeds if the proxy is terminated
        while let Err(e) = self.do_emulation().await {
            log::warn!("input emulation exited: {e}");
            if !self.wait_for_recovery(e).await {
                return;
            }
        }
    }

    /// Waits until emulation should be recreated.
    /// Returns `false` if the proxy was terminated instead.
    async fn wait_for_recovery(&mut self, error: InputEmulationError) -> bool {
        // Creation failures (including denied permission) require explicit consent.
        let session_lost = matches!(
            error,
            InputEmulationError::Emulate(e) if e.is_session_loss()
        );
        tokio::select! {
            reenable = self.wait_for_reenable() => reenable,
            _ = tokio::time::sleep(RECOVERY_DELAY), if session_lost => true,
        }
    }

    /// Handles requests while there is no backend until emulation is reenabled.
    /// Returns `false` if the proxy was terminated instead.
    async fn wait_for_reenable(&mut self) -> bool {
        while let Some(request) = self.next_request().await {
            match request {
                ProxyRequest::Reenable => return true,
                ProxyRequest::Create(handle) => {
                    self.handles.insert(handle);
                }
                ProxyRequest::Remove(handle) => {
                    self.handles.remove(&handle);
                }
                ProxyRequest::Input(..) => { /* never replayed into a later session */ }
            }
        }
        false
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        let mut emulation = loop {
            log::info!("creating input emulation ...");
            let new_emulation = (self.new_emulation)();
            tokio::select! {
                emulation = new_emulation => break emulation.map_err(Into::into)?,
                reenable = self.wait_for_reenable() => if !reenable {
                    return Ok(());
                },
            }
        };
        self.send_event(EmulationProxyEvent::Enabled);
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
        loop {
            let request = tokio::select! {
                result = emulation.dispatch() => {
                    result?;
                    continue;
                }
                request = self.next_request() => match request {
                    Some(request) => request,
                    None => return Ok(()),
                },
            };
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
            }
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
    use std::task::{Context, Poll};
    use tokio::{task::LocalSet, time::timeout};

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
        let proxy = InputEmulationProxy::spawn(None, move || {
            let emulation = InputEmulation {
                emulation: Box::new(FailingEmulation(calls.clone())),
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
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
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
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            proxy.consume(INPUT, 1);
            assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
            assert_eq!(take(&calls).last(), Some(&Call::Terminate));

            proxy.remove(1);
            proxy.remove(2);
            proxy.create(3);
            proxy.reenable();
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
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
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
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
                assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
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
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            drop(proxy);
            settle().await;
            assert_eq!(take(&calls), [Call::Terminate]);
        })
        .await
    }

    /// loses its session without any input
    struct LostEmulation;

    #[async_trait]
    impl Emulation for LostEmulation {
        fn poll_dispatch(&mut self, _: &mut Context<'_>) -> Poll<Result<(), EmulationError>> {
            Poll::Ready(Err(EmulationError::EndOfStream))
        }
        async fn consume(&mut self, _: Event, _: EmulationHandle) -> Result<(), EmulationError> {
            Ok(())
        }
        async fn create(&mut self, _: EmulationHandle) {}
        async fn destroy(&mut self, _: EmulationHandle) {}
        async fn terminate(&mut self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn lost_session_is_recreated_after_a_delay_without_input() {
        local(async {
            let mut proxy = InputEmulationProxy::spawn(None, || async {
                Ok::<_, EmulationCreationError>(InputEmulation {
                    emulation: Box::new(LostEmulation),
                    handles: Default::default(),
                    pressed: Default::default(),
                })
            });
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            assert_eq!(proxy.event().await, EmulationProxyEvent::Disabled);
            let lost = tokio::time::Instant::now();
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            assert_eq!(lost.elapsed(), RECOVERY_DELAY);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn creation_failure_waits_for_reenable() {
        local(async {
            let mut denied = true;
            let mut proxy = InputEmulationProxy::spawn(None, move || {
                let denied = std::mem::replace(&mut denied, false);
                async move {
                    if denied {
                        return Err(EmulationCreationError::NoAvailableBackend);
                    }
                    InputEmulation::new(Some(Backend::Dummy), Default::default()).await
                }
            });
            let wait = timeout(Duration::from_secs(60), proxy.event()).await;
            assert!(wait.is_err());
            proxy.reenable();
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn only_reenable_replaces_a_pending_request() {
        local(async {
            let mut pending = true;
            let mut proxy = InputEmulationProxy::spawn(None, move || {
                let pending = std::mem::replace(&mut pending, false);
                async move {
                    if pending {
                        // the user never answers
                        std::future::pending::<()>().await;
                    }
                    InputEmulation::new(Some(Backend::Dummy), Default::default()).await
                }
            });
            proxy.create(1);
            proxy.remove(1);
            let wait = timeout(Duration::from_secs(60), proxy.event()).await;
            assert!(wait.is_err());
            proxy.reenable();
            assert_eq!(proxy.event().await, EmulationProxyEvent::Enabled);
            proxy.terminate().await;
        })
        .await
    }
}
