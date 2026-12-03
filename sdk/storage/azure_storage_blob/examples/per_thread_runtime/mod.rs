// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Per-thread runtimes for high-throughput downloads.
//!
//! Large downloads move many gigabytes per second through many concurrent connections. On a
//! multi-threaded Tokio runtime, every thread polls sockets that share one I/O driver, and tasks
//! migrate between threads. On large machines this adds cross-thread wake-ups and lock contention
//! that can dominate CPU time and cap throughput.
//!
//! [`PerThreadRuntime`] avoids this by running each SDK task on one of N single-threaded Tokio
//! runtimes, each on its own OS thread with its own I/O driver and timer. A task never moves, so
//! the connection it uses is driven on the same thread that reads its response body.
//!
//! This works through two public extension points:
//!
//! - [`set_async_runtime()`] places the SDK's spawned tasks, such as range-download workers,
//!   on the lanes.
//! - A custom [`HttpClient`] gives each lane its own `reqwest` client, and therefore its own
//!   connection pool. A shared client could hand a connection driven on one lane to a request on
//!   another lane, which reintroduces cross-thread wake-ups.
//!
//! The lane threads run until the process exits.

use async_trait::async_trait;
use azure_core::{
    async_runtime::{set_async_runtime, AbortableTask, AsyncRuntime, SpawnedTask, TaskFuture},
    error::ErrorKind,
    http::{new_http_client, AsyncRawResponse, HttpClient, Request, Transport},
    time::Duration,
    Error,
};
use std::{
    cell::Cell,
    error::Error as StdError,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    task::{Context, Poll},
    thread,
};
use tokio::{runtime::Handle, task::JoinHandle};

thread_local! {
    /// The lane served by the current thread, or `None` for threads that aren't lane threads.
    static CURRENT_LANE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// A pool of single-threaded Tokio runtimes that runs each spawned task on the least-loaded lane.
pub struct PerThreadRuntime {
    handles: Vec<Handle>,
    load: Vec<Arc<AtomicUsize>>,
}

impl PerThreadRuntime {
    /// Starts `lanes` threads, each running a single-threaded Tokio runtime.
    fn start(lanes: usize) -> azure_core::Result<Arc<Self>> {
        let mut handles = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            let (sender, receiver) = mpsc::channel();
            thread::Builder::new()
                .name(format!("blob-lane-{lane}"))
                .spawn(move || {
                    CURRENT_LANE.set(Some(lane));
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("failed to build a lane runtime");
                    sender
                        .send(runtime.handle().clone())
                        .expect("failed to publish the lane handle");
                    runtime.block_on(std::future::pending::<()>());
                })
                .map_err(|e| Error::with_error(ErrorKind::Other, e, "failed to start a lane"))?;
            handles.push(receiver.recv().map_err(|e| {
                Error::with_error(ErrorKind::Other, e, "failed to receive a lane handle")
            })?);
        }
        Ok(Arc::new(Self {
            handles,
            load: (0..lanes).map(|_| Arc::new(AtomicUsize::new(0))).collect(),
        }))
    }

    /// Starts `lanes` single-threaded runtimes and installs them as the SDK's async runtime.
    ///
    /// Returns a [`Transport`] whose requests run on the lane of the calling task. Pass it in the
    /// client options of every client that should use the lanes:
    ///
    /// ```no_run
    /// let transport = PerThreadRuntime::install(16)?;
    /// let options = ClientOptions {
    ///     transport: Some(transport),
    ///     ..Default::default()
    /// };
    /// ```
    ///
    /// Call this before using any SDK client, and only once per process. It returns an error if an
    /// async runtime has already been set.
    pub fn install(lanes: usize) -> azure_core::Result<Transport> {
        if lanes == 0 {
            return Err(Error::with_message(
                ErrorKind::Other,
                "the number of lanes must be greater than zero",
            ));
        }
        let runtime = Self::start(lanes)?;
        set_async_runtime(runtime)?;
        Ok(Transport::new(Arc::new(PerThreadHttpClient::new(lanes))))
    }
}

impl AsyncRuntime for PerThreadRuntime {
    fn spawn(&self, f: TaskFuture) -> SpawnedTask {
        let lane = (0..self.handles.len())
            .min_by_key(|&lane| self.load[lane].load(Ordering::Relaxed))
            .unwrap_or(0);
        let load = self.load[lane].clone();
        load.fetch_add(1, Ordering::Relaxed);
        let task = self.handles[lane].spawn(async move {
            f.await;
            load.fetch_sub(1, Ordering::Relaxed);
        });
        Box::pin(LaneTask(Some(task)))
    }

    fn sleep(&self, duration: Duration) -> TaskFuture {
        Box::pin(tokio::time::sleep(
            duration.try_into().expect("failed to convert the duration"),
        ))
    }

    fn yield_now(&self) -> TaskFuture {
        Box::pin(tokio::task::yield_now())
    }
}

/// A task running on a lane.
struct LaneTask(Option<JoinHandle<()>>);

impl Future for LaneTask {
    type Output = Result<(), Box<dyn StdError + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(handle) = self.0.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        match Pin::new(handle).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                self.0 = None;
                Poll::Ready(result.map_err(|e| Box::new(e) as Box<dyn StdError + Send>))
            }
        }
    }
}

impl AbortableTask for LaneTask {
    fn abort(&self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// An HTTP client that sends each request with the client that belongs to the calling lane.
///
/// Requests from threads that aren't lane threads, such as the thread that makes the initial
/// request of a download, use a separate fallback client.
struct PerThreadHttpClient {
    lanes: Vec<Arc<dyn HttpClient>>,
    fallback: Arc<dyn HttpClient>,
}

impl PerThreadHttpClient {
    fn new(lanes: usize) -> Self {
        Self {
            lanes: (0..lanes).map(|_| new_http_client(None)).collect(),
            fallback: new_http_client(None),
        }
    }
}

impl fmt::Debug for PerThreadHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PerThreadHttpClient")
            .field("lanes", &self.lanes.len())
            .finish()
    }
}

#[async_trait]
impl HttpClient for PerThreadHttpClient {
    async fn execute_request(&self, request: &Request) -> azure_core::Result<AsyncRawResponse> {
        let client = CURRENT_LANE
            .get()
            .and_then(|lane| self.lanes.get(lane))
            .unwrap_or(&self.fallback);
        client.execute_request(request).await
    }
}
