//! A one-way shutdown signal between a server or connection and its handles.

use std::future::pending;

use tokio::sync::watch;

/// Requests shutdown of a server accept loop or of a connection.
///
/// Clones share one signal. Dropping every handle requests nothing: the
/// server or connection keeps running.
#[derive(Debug, Clone)]
pub struct ShutdownHandle {
    /// Holds `true` once shutdown is requested.
    sender: watch::Sender<bool>,
}

impl ShutdownHandle {
    /// Requests shutdown. A second request does nothing.
    pub fn shutdown(&self) {
        self.sender.send_replace(true);
    }
}

/// The waiting side of a [`ShutdownHandle`].
#[derive(Debug)]
pub struct ShutdownSignal {
    /// Observes the shared shutdown flag.
    receiver: watch::Receiver<bool>,
}

impl ShutdownSignal {
    /// Returns whether shutdown has been requested.
    pub(crate) fn is_requested(&self) -> bool {
        *self.receiver.borrow()
    }

    /// Resolves once shutdown is requested. When every handle drops first, it
    /// never resolves, so a loop that waits on it does not spin.
    pub(crate) async fn requested(&mut self) {
        let closed = self
            .receiver
            .wait_for(|requested| *requested)
            .await
            .is_err();
        if closed {
            pending::<()>().await;
        }
    }
}

/// Creates a shutdown handle and the signal that it controls.
pub fn channel() -> (ShutdownHandle, ShutdownSignal) {
    let (sender, receiver) = watch::channel(false);
    (ShutdownHandle { sender }, ShutdownSignal { receiver })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{task, time::timeout};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_request_wakes_the_signal() {
        let (handle, mut signal) = channel();
        assert!(!signal.is_requested());

        let waiter = tokio::spawn(async move {
            signal.requested().await;
            signal
        });
        // On this current-thread runtime, the yield lets the waiter run until
        // it waits.
        task::yield_now().await;
        assert!(!waiter.is_finished(), "signal resolved without a request");

        handle.shutdown();
        let signal = timeout(Duration::from_secs(1), waiter)
            .await
            .expect("signal wakes after a request")
            .expect("waiter task");
        assert!(signal.is_requested());
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_request_resolves_at_once() {
        let (handle, mut signal) = channel();
        handle.shutdown();
        drop(handle);

        timeout(Duration::from_secs(1), signal.requested())
            .await
            .expect("an earlier request resolves");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_last_handle_leaves_a_waiter_waiting() {
        let (handle, mut signal) = channel();
        let waiter = tokio::spawn(async move { signal.requested().await });
        // On this current-thread runtime, the yield lets the waiter run until
        // it waits.
        task::yield_now().await;

        drop(handle);
        assert!(
            timeout(Duration::from_secs(1), waiter).await.is_err(),
            "signal resolved when its last handle dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_handles_never_resolve_the_signal() {
        let (handle, mut signal) = channel();
        drop(handle);

        assert!(
            timeout(Duration::from_secs(1), signal.requested())
                .await
                .is_err(),
            "signal resolved without a request"
        );
        assert!(!signal.is_requested());
    }
}
