// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md

use crate::change_feed::processor::cancellation::RunCancellation;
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
