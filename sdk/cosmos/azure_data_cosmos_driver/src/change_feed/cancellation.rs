// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Run-scoped cancellation, race-safe wake notifications, and ordered operation admission.

use std::{
    cell::RefCell,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    task::Poll,
};

use azure_core::http::StatusCode;
use futures::{
    channel::oneshot,
    future::{BoxFuture, Shared},
    FutureExt,
};

use crate::{CosmosError, CosmosErrorBuilder, CosmosStatus, Result};

/// Cancellation state shared by all actions in one processor run.
///
/// A new run requires a new signal. Notification registration cannot miss an
/// earlier request. Cleanup is not canceled by requesting this signal.
pub struct RunCancellation {
    requested: AtomicBool,
    admission: Mutex<()>,
    notify: Mutex<Option<oneshot::Sender<()>>>,
    notification: Shared<BoxFuture<'static, ()>>,
    diagnostics: std::sync::OnceLock<super::diagnostics::ChangeFeedProcessorDiagnostics>,
}
thread_local! {
    static ADMISSIONS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}
struct Admission;
impl Drop for Admission {
    fn drop(&mut self) {
        ADMISSIONS.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}
#[derive(Debug)]
struct Canceled;
impl std::fmt::Display for Canceled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("processor run canceled")
    }
}
impl std::error::Error for Canceled {}

#[derive(Debug)]
struct UnconfirmedCancellation(CosmosError);
impl std::fmt::Display for UnconfirmedCancellation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("issued mutation or cleanup cancellation is unconfirmed")
    }
}
impl std::error::Error for UnconfirmedCancellation {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl Default for RunCancellation {
    fn default() -> Self {
        let (notify, notification) = oneshot::channel();
        Self {
            requested: AtomicBool::new(false),
            admission: Mutex::new(()),
            notify: Mutex::new(Some(notify)),
            notification: async move {
                let _ = notification.await;
            }
            .boxed()
            .shared(),
            diagnostics: std::sync::OnceLock::new(),
        }
    }
}
impl RunCancellation {
    /// Returns this run's reader, if a processor run has been admitted.
    pub fn diagnostics(&self) -> Option<super::diagnostics::ChangeFeedProcessorDiagnostics> {
        self.diagnostics.get().cloned()
    }

    /// Initializes diagnostics before startup; repeated calls preserve the original run.
    #[doc(hidden)]
    pub fn initialize_diagnostics(
        &self,
        workload_name: &str,
        worker_name: &str,
    ) -> super::diagnostics::ChangeFeedProcessorDiagnostics {
        self.diagnostics
            .get_or_init(|| {
                super::diagnostics::ChangeFeedProcessorDiagnostics::new(
                    workload_name.to_owned(),
                    worker_name.to_owned(),
                )
            })
            .clone()
    }

    /// Records SDK-owned initialization and shutdown boundaries without changing outcomes.
    #[doc(hidden)]
    pub async fn observe_lifecycle<T>(
        &self,
        phase: super::diagnostics::ChangeFeedProcessorPhase,
        future: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        use super::diagnostics::{ChangeFeedProcessorPhase as P, Phase};
        if !matches!(phase, P::Initialization | P::Shutdown) {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message("invalid adapter lifecycle phase")
                .build());
        }
        let mut observation = Phase::new(self.diagnostics(), phase, None);
        let result = observation.scope(future).await;
        observation.finish(&result, if phase == P::Initialization {
            "Initialization failed; startup did not complete. Confirmed partial records are retained."
        } else {
            "Shutdown failed because an originating phase or safe cleanup failed; consult its retained failure. Persistence or release is unconfirmed."
        }, true);
        result
    }

    /// Requests cancellation and wakes every existing or future waiter.
    pub fn request(&self) {
        // A callback can synchronously request stop from its admitted first poll.
        // Nested polls on that thread already hold the same admission gate.
        let _gate = if self.in_admission() {
            None
        } else {
            Some(
                self.admission
                    .lock()
                    .expect("run cancellation admission mutex"),
            )
        };
        if !self.requested.swap(true, Ordering::SeqCst) {
            if let Some(reader) = self.diagnostics() {
                reader.event(
                    "cfp.stop_requested",
                    None,
                    None,
                    "Normal processing admission closed for shutdown.",
                );
                reader.event(
                    "cfp.phase_started",
                    Some(super::diagnostics::ChangeFeedProcessorPhase::Shutdown),
                    None,
                    "Shutdown started.",
                );
            }
        }
        if let Some(notify) = self
            .notify
            .lock()
            .expect("run cancellation notification mutex")
            .take()
        {
            let _ = notify.send(());
        }
    }
    /// Returns whether normal-work admission is closed.
    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }
    /// Waits for cancellation without a lost-registration race.
    pub async fn requested(&self) {
        self.notification.clone().await;
    }
    /// Checks a cooperative local-work boundary.
    ///
    /// # Errors
    ///
    /// Returns status 409 if this run has been canceled.
    pub fn check(&self) -> Result<()> {
        self.admit(|| ())
    }
    /// Orders synchronous admission with cancellation; never retain the lock across I/O.
    ///
    /// # Errors
    ///
    /// Returns status 409 without invoking `action` if cancellation won admission.
    pub fn admit<T>(&self, action: impl FnOnce() -> T) -> Result<T> {
        let _gate = if self.in_admission() {
            None
        } else {
            Some(
                self.admission
                    .lock()
                    .expect("run cancellation admission mutex"),
            )
        };
        if self.is_requested() {
            return Err(Self::error());
        }
        ADMISSIONS.with(|stack| stack.borrow_mut().push(self as *const Self as usize));
        let _admission = Admission;
        Ok(action())
    }

    fn in_admission(&self) -> bool {
        ADMISSIONS.with(|stack| stack.borrow().contains(&(self as *const Self as usize)))
    }
    /// Admits the first poll atomically, then settles without canceling issued work.
    ///
    /// Creating the future alone does not admit or execute it.
    ///
    /// # Errors
    ///
    /// Returns cancellation before admission or the issued operation's failure.
    pub async fn issued<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        let mut future = Box::pin(future);
        let mut issued = false;
        futures::future::poll_fn(|context| {
            if issued {
                return future.as_mut().poll(context);
            }
            match self.admit(|| {
                issued = true;
                future.as_mut().poll(context)
            }) {
                Ok(result) => result,
                Err(error) => Poll::Ready(Err(error)),
            }
        })
        .await
    }
    /// Cancels a read, timer, callback, or lock wait, checking cancellation before every poll.
    ///
    /// Unlike [`issued`](Self::issued), this does not hold the run-wide admission mutex while
    /// polling `future`, and biases toward cancellation so a pending future is never polled
    /// again after [`request`](Self::request) has been called.
    ///
    /// # Errors
    ///
    /// Returns cancellation if it wins the wait, or the operation's failure.
    pub async fn wait<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        self.check()?;
        let mut future = Box::pin(future);
        let mut requested = Box::pin(self.requested());
        futures::future::poll_fn(|context| {
            // Check cancellation first on every poll so a canceled wait never polls `future`
            // again, and never hold `self.admission` while polling user or async code.
            if self.is_requested() || requested.as_mut().poll(context).is_ready() {
                return Poll::Ready(Err(Self::error()));
            }
            match future.as_mut().poll(context) {
                Poll::Ready(result) => {
                    if self.is_requested() {
                        Poll::Ready(Err(Self::error()))
                    } else {
                        Poll::Ready(result)
                    }
                }
                Poll::Pending => {
                    if self.is_requested() || requested.as_mut().poll(context).is_ready() {
                        Poll::Ready(Err(Self::error()))
                    } else {
                        Poll::Pending
                    }
                }
            }
        })
        .await
    }
    /// Returns the explicit intentional-cancellation error.
    pub fn error() -> CosmosError {
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::Conflict))
            .with_source(Canceled)
            .with_message("processor run canceled")
            .build()
    }
    /// Distinguishes intentional cancellation from uncertain writes and cleanup failures.
    pub fn is_canceled(error: &CosmosError) -> bool {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(cause) = source {
            if cause.is::<UnconfirmedCancellation>() {
                return false;
            }
            if cause.is::<Canceled>() {
                return true;
            }
            source = cause.source();
        }
        false
    }

    pub(crate) fn unconfirmed(error: CosmosError) -> CosmosError {
        if Self::is_canceled(&error) {
            CosmosErrorBuilder::from_error(error.clone())
                .with_source(UnconfirmedCancellation(error))
                .with_context("cancellation did not confirm mutation or cleanup success")
                .build()
        } else {
            error
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RunCancellation;
    use futures::{future::pending, FutureExt};

    #[tokio::test]
    async fn cancellation_before_poll_prevents_invocation_and_wakes_late_waiters() {
        let cancel = RunCancellation::default();
        let invoked = std::sync::atomic::AtomicBool::new(false);
        let future = cancel.issued(async {
            invoked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        cancel.request();
        assert!(future.await.is_err());
        assert!(!invoked.load(std::sync::atomic::Ordering::SeqCst));
        cancel.requested().await;
        assert!(cancel.wait(pending::<crate::Result<()>>()).await.is_err());
    }

    #[tokio::test]
    async fn issued_call_settles_after_cancel_but_waiter_is_discarded() {
        let cancel = RunCancellation::default();
        let (send, receive) = futures::channel::oneshot::channel();
        let mut issued = Box::pin(cancel.issued(async {
            receive.await.unwrap();
            Ok(())
        }));
        assert!(futures::poll!(issued.as_mut()).is_pending());
        cancel.request();
        send.send(()).unwrap();
        issued.await.unwrap();
        assert!(cancel.requested().now_or_never().is_some());
    }

    #[tokio::test]
    async fn wait_does_not_repoll_pending_future_after_cancellation() {
        let cancel = RunCancellation::default();
        let (send, receive) = futures::channel::oneshot::channel();
        let resumed_after_cancel = std::sync::atomic::AtomicBool::new(false);
        let mut wait = Box::pin(cancel.wait(async {
            receive.await.unwrap();
            resumed_after_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        // Request cancellation and simultaneously make the inner future ready.
        cancel.request();
        send.send(()).unwrap();
        let outcome = wait.await;
        assert!(RunCancellation::is_canceled(&outcome.unwrap_err()));
        assert!(
            !resumed_after_cancel.load(std::sync::atomic::Ordering::SeqCst),
            "pending future must not be polled again after cancellation is requested"
        );
    }

    #[tokio::test]
    async fn wait_does_not_hold_admission_mutex_during_poll() {
        let cancel = std::sync::Arc::new(RunCancellation::default());
        let cancel_for_thread = cancel.clone();
        let outcome = cancel
            .wait(async move {
                // Request cancellation from another OS thread while inside the first poll.
                // This would deadlock if `wait()` held `self.admission` across `future.poll()`.
                std::thread::spawn(move || cancel_for_thread.request())
                    .join()
                    .expect("cancellation thread completes without blocking on admission mutex");
                Ok(())
            })
            .await;
        assert!(RunCancellation::is_canceled(&outcome.unwrap_err()));
    }
}
