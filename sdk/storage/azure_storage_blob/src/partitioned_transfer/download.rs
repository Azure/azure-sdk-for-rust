// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use std::{
    cmp::min,
    collections::VecDeque,
    future::Future,
    ops::Range,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use crate::models::HttpRange;

use async_trait::async_trait;
use azure_core::{
    async_runtime::{get_async_runtime, SpawnedTask},
    error::ErrorKind,
    http::{headers::Headers, AsyncRawResponse, AsyncResponseBody, Etag, StatusCode},
    Error,
};
use bytes::Bytes;
use futures::{
    channel::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    future::{self, Either},
    stream::FuturesUnordered,
    FutureExt, SinkExt, StreamExt,
};

use crate::models::{drains::SequentialBoundedDrain, http_ranges::ContentRange};

use super::raw_destination::{CopyFence, CopyGate, RawDestination};

use super::*;

#[async_trait]
pub(crate) trait PartitionedDownloadBehavior {
    async fn transfer_range(
        &self,
        range: Option<Range<usize>>,
        etag_lock: Option<Etag>,
    ) -> AzureResult<AsyncRawResponse>;

    /// Called once after the initial response and before any subsequent range
    /// requests are issued, so the behavior can prepare per-download state.
    async fn prepare(&self, initial_headers: &Headers, etag_lock: Option<&Etag>)
        -> AzureResult<()>;
}

/// Returns a stream that runs up to parallel-many ranged downloads at a time.
///
/// Downloads are stored in-order. The returned stream will produce an item only when the next
/// download in the sequence has been buffered, regardless of the state of any other downloads.
/// This means completed ranged downloads may sit for a while while earlier ones complete.
///
/// This implementation makes an initial download request to gauge the actual size of the remote
/// resource while not wasting a roundtrip just for a HEAD request. It then determines the
/// correct set of additional ranges to download and queues them up. The returned `Stream`
/// executes these downloads, maintaining limits for parallel downloads and buffer count.
pub(crate) async fn download<Behavior>(
    range: Option<HttpRange>,
    parallel: NonZero<usize>,
    partition_size: NonZero<usize>,
    client: Arc<Behavior>,
) -> AzureResult<AsyncRawResponse>
where
    Behavior: PartitionedDownloadBehavior + Send + Sync + 'static,
{
    let range: Option<Range<usize>> = range.map(|hr| {
        let start = hr.offset() as usize;
        let end = match hr.length() {
            Some(len) => start + len as usize,
            None => usize::MAX,
        };
        start..end
    });
    let parallel = parallel.get();
    let max_buffers = parallel * 2;
    let partition_size = partition_size.get();

    let (initial_response, stats) =
        get_initial_response_and_analyze(range, partition_size, client.clone()).await?;

    let status = initial_response.status();
    let headers = initial_response.headers().clone();
    let etag_lock = headers.get_optional_str(&"etag".into()).map(Etag::from);

    let mut remaining_ranges = stats
        .map(|s| s.remaining_download_ranges)
        .unwrap_or_default();
    if remaining_ranges.is_empty() {
        return Ok(AsyncRawResponse::new(
            status,
            headers,
            Box::pin(initial_response.into_body()),
        ));
    }
    client.prepare(&headers, etag_lock.as_ref()).await?;
    let total_chunks = remaining_ranges.len() + 1;

    // channel for download workers to send results to their coordinator.
    let (tx, mut rx) = mpsc::unbounded();

    // start with one initial download task at index 0
    let active_tasks_counter = Arc::new(AtomicUsize::new(1));
    let mut next_task_index = 1;
    let mut task_bucket = vec![start_initial_download_task_buffer(
        initial_response,
        tx.clone(),
        active_tasks_counter.clone(),
        partition_size,
    )];

    let mut drain = SequentialBoundedDrain::new(max_buffers);
    let mut tx_opt = Some(tx);

    // This stream maintains up to parallel-many active client downloads at a time while maintaining
    // up to max_buffers-many buffers of length partition_size.
    // It re-sequences these buffers, only yielding the sequentially next buffer when it is ready,
    // regardless of the state of subsequent buffers.
    // Drain serves double duty of holding completed buffers as well as tracking position of the
    // download, indexed by chunk.
    let stream = async_stream::try_stream! {
        while drain.position() < total_chunks {
            // while there is room in the buffer drain and not at max connections, start new range downloads
            while drain.currently_accepting().contains(&next_task_index) && active_tasks_counter.load(Ordering::Relaxed) < parallel {
                match remaining_ranges.pop_front() {
                    Some(range) => {
                        let i = next_task_index;
                        next_task_index += 1;
                        active_tasks_counter.fetch_add(1, Ordering::Relaxed);
                        let t = tx_opt.as_ref().ok_or_else(||Error::with_message(ErrorKind::Other, "Channel closed unexpectedly."))?.clone();
                        task_bucket.push(start_download_task_buffer(client.clone(), range, etag_lock.clone(), t, active_tasks_counter.clone(), i));
                    }
                    None => {
                        // if ranges are finished, we'll never need to clone the transmitter again.
                        // drop this transmitter to ensure channel closes when expected
                        tx_opt = None;
                        break;
                    }
                }
            }

            // await the next completed download
            let channel_message;
            (channel_message, task_bucket) = await_message_while_joining_workers(&mut rx, task_bucket).await?;
            let (idx, bytes) = channel_message?;
            drain.push(idx, bytes)?;

            // return next readied bytes, if any
            while let Some(bytes) = drain.pop() {
                yield bytes;
            }
        }
    };

    Ok(AsyncRawResponse::new(status, headers, Box::pin(stream)))
}

pub(crate) async fn download_into<Behavior>(
    buffer: &mut [u8],
    range: Option<HttpRange>,
    parallel: NonZero<usize>,
    partition_size: NonZero<usize>,
    client: Arc<Behavior>,
) -> AzureResult<(StatusCode, Headers, usize)>
where
    Behavior: PartitionedDownloadBehavior + Send + Sync + 'static,
{
    let insufficient_buffer_err =
        || Error::with_message(ErrorKind::Io, "Insufficient buffer length.");

    let missing_bytes_err = |expected: usize, actual: usize| {
        Error::with_message(
            ErrorKind::Other,
            format!("Download incomplete. Expected to read {expected} bytes, but read {actual} bytes. Bytes may not have been written to buffer in the correct positions."),
        )
    };

    let range: Option<Range<usize>> = range.map(|hr| {
        let start = hr.offset() as usize;
        let end = match hr.length() {
            Some(len) => start + len as usize,
            None => usize::MAX,
        };
        start..end
    });
    let parallel = parallel.get();
    let partition_size = partition_size.get();

    let (initial_response, response_analysis) =
        get_initial_response_and_analyze(range, partition_size, client.clone()).await?;

    let status = initial_response.status();
    let headers = initial_response.headers().clone();
    let etag_lock = headers.get_optional_str(&"etag".into()).map(Etag::from);

    // if no response analysis, no subsequent gets, therefore just copy to buffer and return
    let Some(mut response_analysis) = response_analysis else {
        return initial_response
            .into_body()
            .collect_into(buffer)
            .await
            .map(|read| (status, headers, read));
    };

    // fail fast for buffer overflow
    if response_analysis.overall_download_range.len() > buffer.len() {
        return Err(insufficient_buffer_err());
    }

    client.prepare(&headers, etag_lock.as_ref()).await?;

    // if no real parallelism, just sequentially go through the ranges and write to buffer
    if parallel == 1 {
        let mut total_read = initial_response.into_body().collect_into(buffer).await?;
        for range in response_analysis.remaining_download_ranges {
            total_read += client
                .transfer_range(Some(range), etag_lock.clone())
                .await?
                .into_body()
                .collect_into(&mut buffer[total_read..])
                .await?;
        }
        let expected_total_read = response_analysis.overall_download_range.len();
        if expected_total_read != total_read {
            return Err(missing_bytes_err(expected_total_read, total_read));
        }
        return Ok((status, headers, total_read));
    }

    /* There's no sound way to have parallel workers operate on a borrowed buffer. Instead, we will
     * parallelize only the reading from download streams, sending the resulting Bytes straight into
     * a channel.
     * Back here, we will asynchronously, but without concurrency, poll that channel and write the
     * Bytes it produces into the borrowed destination buffer.
     * Assuming we can copy bytes in memory faster than the network can produce them, there should
     * be no significant buildup of memory in this channel.
     */
    let (mut tx, mut rx) = mpsc::unbounded();
    // worker that does nothing but monitor active download workers and spawn new ones
    let downloads_manager_handle = get_async_runtime().spawn(Box::pin(async move {
        // the starting offset of the overall download range
        // bytes at this position are written to position 0 of `buffer`
        let src_offset = response_analysis.overall_download_range.start;

        let mut download_workers = Vec::with_capacity(parallel);
        download_workers.push(start_initial_download_task_channel(
            initial_response,
            0,
            tx.clone(),
        ));

        while let Some(range) = response_analysis.remaining_download_ranges.pop_front() {
            while download_workers.len() >= parallel {
                (_, _, download_workers) = future::select_all(download_workers).await;
            }
            download_workers.push(start_download_task_channel(
                client.clone(),
                range.clone(),
                range.start - src_offset,
                etag_lock.clone(),
                tx.clone(),
            ));
        }
        if let Err(error) = future::try_join_all(download_workers).await {
            _ = tx.send(Err(map_spawned_task_error(error))).await;
        }
    }));

    let mut total_read = 0;
    while let Ok(msg) = rx.recv().await {
        let (write_offset, bytes) = msg?;
        if write_offset
            .checked_add(bytes.len())
            .ok_or_else(insufficient_buffer_err)?
            > buffer.len()
        {
            return Err(insufficient_buffer_err());
        }
        buffer[write_offset..write_offset + bytes.len()].copy_from_slice(&bytes);
        total_read += bytes.len();
    }

    let expected_total_read = response_analysis.overall_download_range.len();
    if expected_total_read != total_read {
        return Err(missing_bytes_err(expected_total_read, total_read));
    }
    downloads_manager_handle
        .await
        .map_err(map_spawned_task_error)?;

    Ok((status, headers, total_read))
}

/// Downloads into caller-owned memory, with each worker copying body fragments straight into
/// its own disjoint region of the destination.
///
/// This follows [`download_into`], with the same initial request and range analysis, but
/// avoids funnelling every write through one task. The first response supplies the blob's
/// size and ETag. Capacity is checked against that size before any destination byte is
/// written, and every later range request is locked to that ETag.
///
/// Errors stop new ranges from being scheduled, and already started workers are drained
/// before the error is returned. Workers are spawned, and aborting or dropping a spawned task
/// does not join it, so a [`CopyFence`] guards the destination instead: dropping this future
/// synchronously revokes every worker's access, waiting for any copy in progress. HTTP reads
/// may outlive the future, but their later copies fail without touching the destination.
///
/// On error or cancellation the destination may be partially written.
pub(crate) async fn download_into_raw<Behavior>(
    destination: RawDestination,
    range: Option<HttpRange>,
    parallel: NonZero<usize>,
    partition_size: NonZero<usize>,
    client: Arc<Behavior>,
) -> AzureResult<(StatusCode, Headers, usize)>
where
    Behavior: PartitionedDownloadBehavior + Send + Sync + 'static,
{
    let invalid = |message: &'static str| Error::with_message(ErrorKind::Other, message);

    destination.validate()?;
    let max_download_range = checked_range(range)?.unwrap_or(0..usize::MAX);
    if max_download_range.is_empty() {
        return Err(invalid("Provided range must have length > 0."));
    }
    let requested_start = max_download_range.start;
    let parallel = parallel.get();
    let partition_size = partition_size.get();

    let initial_response = download_with_empty_blob_safety(
        client.as_ref(),
        requested_start
            ..min(
                max_download_range.end,
                requested_start.saturating_add(partition_size),
            ),
    )
    .await?;
    // The shared analysis parses this header, so reject one it cannot parse safely first.
    parse_content_range_checked(initial_response.headers())?;
    let response_analysis =
        analyze_initial_response(&initial_response, partition_size, max_download_range.end)?;

    let status = initial_response.status();
    let headers = initial_response.headers().clone();
    let etag_lock = headers.get_optional_str(&"etag".into()).map(Etag::from);

    // Without range information the only legitimate response is an empty resource.
    let Some(mut response_analysis) = response_analysis else {
        let mut body = initial_response.into_body();
        while let Some(bytes) = body.next().await {
            if !bytes?.is_empty() {
                return Err(invalid("Download response has data but no Content-Range."));
            }
        }
        return Ok((status, headers, 0));
    };

    let total_len = parse_content_range_checked(&headers)?
        .and_then(|content_range| content_range.total_len)
        .ok_or_else(|| invalid("Download response has no total length."))?;
    let overall = response_analysis.overall_download_range.clone();
    let initial = response_analysis.initial_download_range.clone();
    if overall.start != requested_start
        || initial.start != overall.start
        || initial.is_empty()
        || initial.end > overall.end
    {
        return Err(invalid(
            "Download response range does not match the requested range.",
        ));
    }
    // Fail before any destination write.
    if overall.len() > destination.capacity() {
        return Err(Error::with_message(
            ErrorKind::Io,
            "Insufficient buffer length.",
        ));
    }
    if !response_analysis.remaining_download_ranges.is_empty() {
        if etag_lock.is_none() {
            return Err(invalid("Download response has no ETag to lock ranges to."));
        }
        client.prepare(&headers, etag_lock.as_ref()).await?;
    }

    let workers = parallel.min(1 + response_analysis.remaining_download_ranges.len());
    let fence = CopyFence::new(destination, workers);
    let mut free_workers: Vec<usize> = (0..workers).collect();
    let mut active = FuturesUnordered::new();
    let mut initial_response = Some(initial_response);
    let mut total_written = 0usize;
    let mut first_error = None;
    loop {
        while first_error.is_none() {
            let Some(worker) = free_workers.pop() else {
                break;
            };
            let (range, response) = match initial_response.take() {
                Some(response) => (initial.clone(), Some(response)),
                None => match response_analysis.remaining_download_ranges.pop_front() {
                    Some(range) => (range, None),
                    None => {
                        free_workers.push(worker);
                        break;
                    }
                },
            };
            active.push(start_download_task_raw(
                worker,
                client.clone(),
                response,
                RawRange {
                    destination_offset: range.start - overall.start,
                    range,
                    total_len,
                },
                etag_lock.clone(),
                fence.gate(worker),
            ));
        }
        let Some((worker, result)) = active.next().await else {
            break;
        };
        free_workers.push(worker);
        match result {
            Ok(written) => total_written += written,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }
    if total_written != overall.len() {
        return Err(Error::with_message(
            ErrorKind::Other,
            format!(
                "Download incomplete. Expected to read {} bytes, but read {total_written} bytes.",
                overall.len()
            ),
        ));
    }
    Ok((status, headers, total_written))
}

/// Converts a range to `usize` offsets, failing instead of overflowing.
fn checked_range(range: Option<HttpRange>) -> AzureResult<Option<Range<usize>>> {
    let out_of_range = || {
        Error::with_message(
            ErrorKind::Other,
            "Download range does not fit in this platform's address space.",
        )
    };
    range
        .map(|range| {
            let start = usize::try_from(range.offset()).map_err(|_| out_of_range())?;
            let end = match range.length() {
                Some(len) => start
                    .checked_add(usize::try_from(len).map_err(|_| out_of_range())?)
                    .ok_or_else(out_of_range)?,
                None => usize::MAX,
            };
            Ok(start..end)
        })
        .transpose()
}

/// Parses the `Content-Range` header, rejecting an inclusive end of `usize::MAX`.
///
/// The shared parser converts the inclusive end to an exclusive one by adding 1, which would
/// overflow for that value. Raw downloads use the parsed range to bound memory writes, so they
/// fail instead of relying on a wrapped or panicking result.
fn parse_content_range_checked(headers: &Headers) -> AzureResult<Option<ContentRange>> {
    let inclusive_end = headers
        .get_optional_str(&"content-range".into())
        .and_then(|value| value.strip_prefix("bytes "))
        .and_then(|value| value.split_once('/'))
        .and_then(|(range, _)| range.split_once('-'))
        .and_then(|(_, end)| end.parse::<usize>().ok());
    if inclusive_end == Some(usize::MAX) {
        return Err(Error::with_message(
            ErrorKind::DataConversion,
            "Content-Range end is out of range.",
        ));
    }
    headers.get_optional_as::<ContentRange, _>(&"content-range".into())
}

/// A range for one raw download worker.
struct RawRange {
    /// The range of the remote resource to download.
    range: Range<usize>,
    /// Where in the destination the range starts.
    destination_offset: usize,
    /// The expected total length of the remote resource.
    total_len: usize,
}

/// Spawns a worker for one range, and returns a future for its worker index and result.
///
/// The worker uses `initial_response` when given, and otherwise requests the range under the
/// ETag lock. It validates the response, and streams the body through `gate` into the
/// destination. Panics in the worker become errors.
fn start_download_task_raw<Behavior: PartitionedDownloadBehavior + Send + Sync + 'static>(
    worker: usize,
    client: Arc<Behavior>,
    initial_response: Option<AsyncRawResponse>,
    raw_range: RawRange,
    etag_lock: Option<Etag>,
    gate: CopyGate,
) -> impl Future<Output = (usize, AzureResult<usize>)> {
    let (sender, receiver) = oneshot::channel();
    let handle = get_async_runtime().spawn(Box::pin(async move {
        let work = async {
            let response = match initial_response {
                Some(response) => response,
                None => {
                    client
                        .transfer_range(Some(raw_range.range.clone()), etag_lock.clone())
                        .await?
                }
            };
            validate_raw_response(&response, &raw_range, etag_lock.as_ref())?;
            copy_body_into_gate(
                response.into_body(),
                &gate,
                raw_range.destination_offset,
                raw_range.range.len(),
            )
            .await
        };
        let result = AssertUnwindSafe(work)
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                Err(Error::with_message(
                    ErrorKind::Other,
                    "Download worker panicked.",
                ))
            });
        // The receiver is gone only if the download future was dropped, in which case the
        // fence has already revoked this worker's access to the destination.
        let _ = sender.send(result);
    }));
    async move {
        let result = match handle.await {
            Ok(()) => receiver.await.unwrap_or_else(|_| {
                Err(Error::with_message(
                    ErrorKind::Other,
                    "Download worker returned no result.",
                ))
            }),
            Err(error) => Err(map_spawned_task_error(error)),
        };
        (worker, result)
    }
}

/// Checks that a response is exactly the requested range of the expected resource.
fn validate_raw_response(
    response: &AsyncRawResponse,
    raw_range: &RawRange,
    etag_lock: Option<&Etag>,
) -> AzureResult<()> {
    let mismatch = |message: &'static str| Error::with_message(ErrorKind::Other, message);
    let headers = response.headers();
    if response.status() != StatusCode::PartialContent {
        return Err(mismatch("Download range request did not return HTTP 206."));
    }
    let content_range = parse_content_range_checked(headers)?
        .ok_or_else(|| mismatch("Download response is missing Content-Range."))?;
    if content_range.range != Some((raw_range.range.start, raw_range.range.end))
        || content_range.total_len != Some(raw_range.total_len)
    {
        return Err(mismatch(
            "Download response Content-Range does not match the request.",
        ));
    }
    if let Some(etag) = etag_lock {
        if headers.get_optional_str(&"etag".into()) != Some(etag.as_ref()) {
            return Err(mismatch("Download response ETag changed."));
        }
    }
    if headers
        .get_optional_as::<u64, _>(&"content-length".into())?
        .is_some_and(|len| len != raw_range.range.len() as u64)
    {
        return Err(mismatch(
            "Download response Content-Length does not match the request.",
        ));
    }
    Ok(())
}

/// Streams a response body into the destination at `offset`, requiring exactly `count` bytes.
async fn copy_body_into_gate(
    mut body: AsyncResponseBody,
    gate: &CopyGate,
    offset: usize,
    count: usize,
) -> AzureResult<usize> {
    let mut written = 0;
    while let Some(bytes) = body.next().await {
        let bytes = bytes?;
        if bytes.len() > count - written {
            return Err(Error::with_message(
                ErrorKind::Other,
                "Download body exceeds the requested range.",
            ));
        }
        gate.copy(offset + written, &bytes)?;
        written += bytes.len();
    }
    if written != count {
        return Err(Error::with_message(
            ErrorKind::Other,
            format!(
                "Download incomplete. Expected to read {count} bytes, but read {written} bytes."
            ),
        ));
    }
    Ok(written)
}

async fn get_initial_response_and_analyze<Behavior>(
    range: Option<Range<usize>>,
    partition_size: usize,
    client: Arc<Behavior>,
) -> AzureResult<(AsyncRawResponse, Option<InitialResponseAnalysis>)>
where
    Behavior: PartitionedDownloadBehavior + Send + Sync + 'static,
{
    // Outer bound estimate of the resource range that will be downloaded. The actual download
    // range will never exceed these bounds, but it may be smaller, based on the actual size
    // of the remote resource.
    let max_download_range = range.unwrap_or(0..usize::MAX);
    if max_download_range.is_empty() {
        return Err(Error::with_message(
            ErrorKind::Other,
            "Provided range must have length > 0.",
        ));
    }

    let initial_response = download_with_empty_blob_safety(
        client.as_ref(),
        max_download_range.start
            ..min(
                max_download_range.end,
                max_download_range.start.saturating_add(partition_size),
            ),
    )
    .await?;

    let stats =
        analyze_initial_response(&initial_response, partition_size, max_download_range.end)?;

    Ok((initial_response, stats))
}

/// Race awaiting a message vs checking if tasks have completed successfully,
/// until either message is received or a task failure is found.
///
/// # Returns
///
/// - Returns Ok with received message and remaining un-joined tasks.
/// - Returns Err if channel closed before a message received.
/// - Returns Err if joined task closed with an error.
async fn await_message_while_joining_workers<T>(
    receiver: &mut UnboundedReceiver<T>,
    mut task_bucket: Vec<SpawnedTask>,
) -> AzureResult<(T, Vec<SpawnedTask>)> {
    let on_recv_err = |_| {
        Error::with_message(
            ErrorKind::Other,
            "Download incomplete. Premature channel close.",
        )
    };

    let mut message_fut = receiver.recv();
    // `task_bucket` may be empty. `select_all` cannot handle that.
    while !task_bucket.is_empty() {
        match future::select(message_fut, future::select_all(task_bucket)).await {
            Either::Left((message, task_select)) => {
                return Ok((message.map_err(on_recv_err)?, task_select.into_inner()));
            }
            Either::Right(((completed_task, _, remaining_tasks), m_fut)) => {
                completed_task.map_err(map_spawned_task_error)?;
                task_bucket = remaining_tasks;
                message_fut = m_fut;
            }
        }
    }

    Ok((message_fut.await.map_err(on_recv_err)?, task_bucket))
}

/// Spawns a worker to take the given raw response and stream it into a buffer.
/// That buffer result is then sent through sender with chunk index 0.
fn start_initial_download_task_buffer(
    initial_response: AsyncRawResponse,
    mut sender: UnboundedSender<Result<(usize, Bytes), Error>>,
    active_tasks_counter: Arc<AtomicUsize>,
    partition_size: usize,
) -> SpawnedTask {
    get_async_runtime().spawn(Box::pin(async move {
        let mut dst = vec![0u8; partition_size];
        let res = initial_response
            .into_body()
            .collect_into(&mut dst)
            .await
            // this is the initial download task, it's chunk index is 0
            .map(|_| (0usize, dst.into()));
        active_tasks_counter.fetch_sub(1, Ordering::Relaxed);
        let _send_res = sender.send(res).await;
    }))
}

/// Spawns a worker to request the given range and stream it into a buffer.
/// That buffer result is then sent through sender with the given chunk index.
fn start_download_task_buffer<Behavior: PartitionedDownloadBehavior + Send + Sync + 'static>(
    client: Arc<Behavior>,
    range: Range<usize>,
    etag_lock: Option<Etag>,
    mut sender: UnboundedSender<Result<(usize, Bytes), Error>>,
    active_tasks_counter: Arc<AtomicUsize>,
    chunk_idx: usize,
) -> SpawnedTask {
    get_async_runtime().spawn(Box::pin(async move {
        let mut dst = vec![0u8; range.len()];
        let res = async {
            client
                .transfer_range(Some(range), etag_lock)
                .await?
                .into_body()
                .collect_into(&mut dst)
                .await
        }
        .await;
        if let Ok(count) = res {
            dst.truncate(count);
        }
        active_tasks_counter.fetch_sub(1, Ordering::Relaxed);
        let _send_res = sender.send(res.map(|_| (chunk_idx, dst.into()))).await;
    }))
}

/// Spawns a worker to take the given raw response and stream it through a channel.
/// Worker terminates gracefully on download error or channel send error.
///
/// # Arguments
///
/// - initial_response: the initial download response to stream into a channel.
/// - destination_offset: offset in the final destination buffer that this response is meant to be
///   written into.
/// - sender: channel to send network Bytes through along with the destination buffer offset to
///   write those exact bytes to.
fn start_initial_download_task_channel(
    initial_response: AsyncRawResponse,
    destination_offset: usize,
    sender: UnboundedSender<Result<(usize, Bytes), Error>>,
) -> SpawnedTask {
    get_async_runtime().spawn(Box::pin(async move {
        _ = body_to_channel(initial_response.into_body(), destination_offset, sender).await;
    }))
}

/// Spawns a worker to request the given range and stream it through a channel.
/// Worker terminates gracefully on download error or channel send error.
///
/// # Arguments
///
/// - client: Client to request a range from.
/// - range: The range to request.
/// - destination_offset: offset in the final destination buffer that the response is meant to be
///   written into.
/// - etag_lock: etag to lock on for this ranged request.
/// - sender: channel to send network Bytes through along with the destination buffer offset to
///   write those exact bytes to.
fn start_download_task_channel<Behavior: PartitionedDownloadBehavior + Send + Sync + 'static>(
    client: Arc<Behavior>,
    range: Range<usize>,
    destination_offset: usize,
    etag_lock: Option<Etag>,
    mut sender: UnboundedSender<Result<(usize, Bytes), Error>>,
) -> SpawnedTask {
    get_async_runtime().spawn(Box::pin(async move {
        _ = match client.transfer_range(Some(range), etag_lock).await {
            Ok(response) => body_to_channel(response.into_body(), destination_offset, sender).await,
            Err(err) => sender.send(Err(err)).await,
        };
    }))
}

/// Takes an AsyncResponseBody and streams it through a channel, using the given `destination_offset`
/// to calculate the offset for each individual Bytes message.
/// When receiving an error from `body`, sends that error through the channel and terminates.
/// Immediately returns on error sending a message through the channel.
async fn body_to_channel(
    mut body: AsyncResponseBody,
    mut destination_offset: usize,
    mut sender: UnboundedSender<Result<(usize, Bytes), Error>>,
) -> std::result::Result<(), mpsc::SendError> {
    const CHANNEL_BATCH_LEN: usize = 8;
    let mut batch_counter = BatchCounter::<CHANNEL_BATCH_LEN>::new();
    while let Some(result) = body.next().await {
        match result {
            Ok(bytes) => {
                let bytes_len = bytes.len();
                sender.feed(Ok((destination_offset, bytes))).await?;
                destination_offset += bytes_len;
                if batch_counter.eval() {
                    sender.flush().await?;
                }
            }
            Err(err) => {
                return sender.send(Err(err)).await;
            }
        };
    }
    sender.flush().await
}

/// Performs a `transfer_range()` call with the given range. If this results in a
/// RequestedRangeNotSatisfiable error, and if the requested range begins at the
/// start of the blob, retries the operation without a range argument.
/// This handles the service's edge case where a ranged get on an empty blob
/// always fails. Retrying with an empty range gives the correct empty blob data
/// as well as all the header information we expect.
async fn download_with_empty_blob_safety<Behavior>(
    client: &Behavior,
    range: Range<usize>,
) -> AzureResult<AsyncRawResponse>
where
    Behavior: PartitionedDownloadBehavior + Send + Sync + 'static,
{
    let range_start = range.start;
    match client.transfer_range(Some(range), None).await {
        Ok(response) => Ok(response),
        Err(err) => match (err.http_status(), range_start) {
            (Some(StatusCode::RequestedRangeNotSatisfiable), 0) => {
                client.transfer_range(None, None).await
            }
            _ => Err(err),
        },
    }
}

struct InitialResponseAnalysis {
    overall_download_range: Range<usize>,
    initial_download_range: Range<usize>,
    remaining_download_ranges: VecDeque<Range<usize>>,
}
/// Reads over the response headers of the initial download response and compiles all relevant
/// information to perform the remaining downloads and arrange all resulting bytes.
///
/// # Returns
///
/// Ok(Some(analysis)) if the appropriate information was available.
///
/// Ok(None) if the appropriate information was not available.
///
/// Err(error) if there was an error parsing the appropriate information.
fn analyze_initial_response(
    initial_response: &AsyncRawResponse,
    partition_len: usize,
    max_range_end: usize,
) -> AzureResult<Option<InitialResponseAnalysis>> {
    if let Some(content_range) = initial_response
        .headers()
        .get_optional_as::<ContentRange, _>(&"content-range".into())?
    {
        if let (Some(received_range), Some(resource_len)) =
            (content_range.range, content_range.total_len)
        {
            let remainder_start = received_range.1;
            let remainder_end = min(max_range_end, resource_len);
            return Ok(Some(InitialResponseAnalysis {
                overall_download_range: received_range.0..remainder_end,
                initial_download_range: received_range.0..received_range.1,
                remaining_download_ranges: (remainder_start..remainder_end)
                    .step_by(partition_len)
                    .map(|i| i..min(i.saturating_add(partition_len), remainder_end))
                    .collect(),
            }));
        }
    }
    Ok(None)
}

fn map_spawned_task_error(err: Box<dyn std::error::Error + Send>) -> Error {
    Error::with_message(ErrorKind::Other, err.to_string())
}

/// Counter which evaluates to true exactly every n evaluations.
struct BatchCounter<const LEN: usize> {
    count: usize,
}
impl<const LEN: usize> BatchCounter<LEN> {
    fn new() -> Self {
        Self { count: 0 }
    }
    /// Evaluates to true every n evaluations, otherwise false.
    fn eval(&mut self) -> bool {
        self.count = (self.count + 1) % LEN;
        self.count == 0
    }
}

trait DownloadRangeFuture: Future + Send {}
impl<T: Future + Send> DownloadRangeFuture for T {}

#[cfg(test)]
mod tests {
    use std::cmp::min;

    use azure_core::{
        http::{
            headers::{Header, Headers},
            Etag, StatusCode,
        },
        stream::BytesStream,
    };
    use futures::channel::oneshot;

    use azure_core_test::ErrorKind;
    use tokio::{
        sync::Mutex,
        time::{sleep, Duration},
    };

    use super::*;

    pub const KB: usize = 1024;
    pub const MB: usize = KB * 1024;
    pub const GB: usize = MB * 1024;

    #[derive(Clone, Debug)]
    enum MockPartitionedDownloadBehaviorInvocation {
        TransferRange(Option<Range<usize>>, Option<Etag>),
    }

    struct MockPartitionedDownloadBehavior {
        pub invocations: Mutex<Vec<MockPartitionedDownloadBehaviorInvocation>>,
        pub data: Bytes,
        pub delay_millis: Option<Range<u64>>,
        pub etag: Mutex<Option<Etag>>,
        pub fault: Option<MockFault>,
        pub pause: Option<MockPause>,
        pub stats: Arc<MockStats>,
    }

    #[derive(Clone, Default)]
    struct MockOptions {
        /// When provided, will select a random sleep time in milliseconds within the given range.
        delay_millis_range: Option<Range<u64>>,

        /// Sets the initial ETag to match against and return in responses.
        etag: Option<Etag>,

        /// Makes the response for one range invalid.
        fault: Option<MockFault>,

        /// Holds response bodies back until `MockStats::release()`.
        pause: Option<MockPause>,
    }

    /// Breaks the response to the request starting at `start`.
    #[derive(Clone, Copy)]
    struct MockFault {
        start: usize,
        kind: MockFaultKind,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum MockFaultKind {
        WrongRange,
        OverflowingRange,
        WrongTotal,
        WrongLength,
        WrongStatus,
        WrongEtag,
        MissingContentRange,
        ShortBody,
        LongBody,
        TransferError,
        BodyError,
        Panic,
    }

    #[derive(Clone, Copy)]
    enum MockPause {
        All,
        Start(usize),
    }

    /// Observes requests and bodies that are still in flight.
    #[derive(Default)]
    struct MockStats {
        active: AtomicUsize,
        max_active: AtomicUsize,
        paused: std::sync::Mutex<Vec<oneshot::Sender<()>>>,
    }

    impl MockStats {
        fn paused_count(&self) -> usize {
            self.paused.lock().unwrap().len()
        }

        fn release(&self) {
            for sender in self.paused.lock().unwrap().drain(..) {
                let _ = sender.send(());
            }
        }
    }

    /// Counts a request as active until its response body is dropped.
    struct ActiveGuard(Arc<MockStats>);

    impl ActiveGuard {
        fn new(stats: Arc<MockStats>) -> Self {
            let active = stats.active.fetch_add(1, Ordering::SeqCst) + 1;
            stats.max_active.fetch_max(active, Ordering::SeqCst);
            Self(stats)
        }
    }

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.0.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl MockPartitionedDownloadBehavior {
        pub fn new(data: impl Into<Bytes>, options: Option<MockOptions>) -> Self {
            Self {
                invocations: Mutex::new(vec![]),
                data: data.into(),
                delay_millis: options.clone().and_then(|o| o.delay_millis_range),
                etag: Mutex::new(options.clone().and_then(|o| o.etag)),
                fault: options.clone().and_then(|o| o.fault),
                pause: options.and_then(|o| o.pause),
                stats: Arc::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl PartitionedDownloadBehavior for MockPartitionedDownloadBehavior {
        async fn prepare(
            &self,
            _initial_headers: &Headers,
            _etag_lock: Option<&Etag>,
        ) -> AzureResult<()> {
            Ok(())
        }

        async fn transfer_range(
            &self,
            requested_range: Option<Range<usize>>,
            etag_lock: Option<Etag>,
        ) -> AzureResult<AsyncRawResponse> {
            {
                self.invocations.lock().await.push(
                    MockPartitionedDownloadBehaviorInvocation::TransferRange(
                        requested_range.clone(),
                        etag_lock.clone(),
                    ),
                );
            }

            // if etag lock AND if the mock is configured to use it, error if mismatch
            if let Some(etag) = etag_lock {
                if let Some(mock_etag) = self.etag.lock().await.as_ref() {
                    if etag != *mock_etag {
                        return Err(Error::with_message(ErrorKind::Other, "Mismatched etag"));
                    }
                }
            }

            let active_guard = ActiveGuard::new(self.stats.clone());
            if let Some(delay_millis_range) = self.delay_millis.clone() {
                let millis = rand::random_range(delay_millis_range);
                sleep(Duration::from_millis(millis)).await
            }

            struct ContentLength(usize);
            impl Header for ContentLength {
                fn name(&self) -> azure_core::http::headers::HeaderName {
                    "content-length".into()
                }
                fn value(&self) -> azure_core::http::headers::HeaderValue {
                    self.0.to_string().into()
                }
            }
            let mut headers = Headers::new();
            if let Some(etag) = self.etag.lock().await.as_ref() {
                headers.insert("etag", etag.to_string());
            }
            match (requested_range, self.data.len()) {
                (Some(range), data_len) => {
                    if range.start >= data_len {
                        return Err(ErrorKind::HttpResponse {
                            status: StatusCode::RequestedRangeNotSatisfiable,
                            error_code: Some("InvalidRange".into()),
                            raw_response: None,
                        }
                        .into_error());
                    }
                    let requested_start = range.start;
                    let range = range.start..min(range.end, data_len);
                    let fault = self
                        .fault
                        .filter(|fault| fault.start == requested_start)
                        .map(|fault| fault.kind);
                    if fault == Some(MockFaultKind::TransferError) {
                        return Err(Error::with_message(
                            ErrorKind::Other,
                            "Injected transfer failure",
                        ));
                    }

                    let mut status = StatusCode::PartialContent;
                    let mut content_range = ContentRange {
                        range: Some((range.start, range.end.saturating_sub(1))),
                        total_len: Some(self.data.len()),
                    };
                    let mut content_length = range.len();
                    let mut body = self.data.slice(range.clone());
                    match fault {
                        Some(MockFaultKind::WrongRange) => {
                            content_range.range = Some((range.start + 1, range.end))
                        }
                        Some(MockFaultKind::OverflowingRange) => {
                            content_range.range = Some((range.start, usize::MAX))
                        }
                        Some(MockFaultKind::WrongTotal) => {
                            content_range.total_len = Some(data_len + 1)
                        }
                        Some(MockFaultKind::WrongLength) => content_length += 1,
                        Some(MockFaultKind::WrongStatus) => status = StatusCode::Ok,
                        Some(MockFaultKind::WrongEtag) => headers.insert("etag", "\"changed\""),
                        Some(MockFaultKind::ShortBody) => body = body.slice(..body.len() - 1),
                        Some(MockFaultKind::LongBody) => {
                            let mut longer = body.to_vec();
                            longer.push(255);
                            body = longer.into();
                        }
                        _ => {}
                    }
                    if !range.is_empty() && fault != Some(MockFaultKind::MissingContentRange) {
                        headers.add(content_range)?
                    };
                    headers.add(ContentLength(content_length))?;

                    let pause = match self.pause {
                        Some(MockPause::All) => true,
                        Some(MockPause::Start(start)) => start == requested_start,
                        None => false,
                    }
                    .then(|| {
                        let (sender, receiver) = oneshot::channel();
                        self.stats.paused.lock().unwrap().push(sender);
                        receiver
                    });
                    if pause.is_none()
                        && !matches!(fault, Some(MockFaultKind::BodyError | MockFaultKind::Panic))
                    {
                        return Ok(AsyncRawResponse::new(
                            status,
                            headers,
                            Box::pin(BytesStream::from(body)),
                        ));
                    }
                    let stream = async_stream::try_stream! {
                        let _active_guard = active_guard;
                        if let Some(pause) = pause {
                            pause
                                .await
                                .map_err(|_| Error::with_message(ErrorKind::Other, "Pause dropped"))?;
                        }
                        let middle = body.len() / 2;
                        yield body.slice(..middle);
                        if fault == Some(MockFaultKind::BodyError) {
                            Err(Error::with_message(ErrorKind::Other, "Injected body failure"))?;
                        }
                        assert!(fault != Some(MockFaultKind::Panic), "Injected worker panic");
                        yield body.slice(middle..);
                    };
                    Ok(AsyncRawResponse::new(status, headers, Box::pin(stream)))
                }
                (None, 0) => {
                    headers.add(ContentRange {
                        range: None,
                        total_len: None,
                    })?;
                    headers.add(ContentLength(0))?;
                    Ok(AsyncRawResponse::new(
                        StatusCode::Ok,
                        headers,
                        Box::pin(BytesStream::new_empty()),
                    ))
                }
                (None, data_len) => {
                    headers.add(ContentRange {
                        range: Some((0, data_len - 1)),
                        total_len: Some(data_len),
                    })?;
                    headers.add(ContentLength(data_len))?;
                    Ok(AsyncRawResponse::new(
                        StatusCode::Ok,
                        headers,
                        Box::pin(BytesStream::from(self.data.clone())),
                    ))
                }
            }
        }
    }

    struct SingleRangeArgSet {
        partition_len: usize,
        download_range: Option<(usize, usize)>,
    }
    fn single_range_args(data_len: usize) -> impl IntoIterator<Item = SingleRangeArgSet> {
        // trait not implemented for usize
        let part_len = data_len / 5;
        let extra = data_len / 5;
        let offset = data_len / 5;

        let start_range = (0, part_len);
        let mid_range = (offset, offset + part_len);
        let end_range = (data_len - part_len, data_len);
        [
            // exact len
            SingleRangeArgSet {
                partition_len: data_len,
                download_range: None,
            },
            // oversize len
            SingleRangeArgSet {
                partition_len: data_len + extra,
                download_range: None,
            },
            // exact range len (start)
            SingleRangeArgSet {
                partition_len: part_len,
                download_range: Some(start_range),
            },
            // oversize range len (start)
            SingleRangeArgSet {
                partition_len: part_len + extra,
                download_range: Some(start_range),
            },
            // exact range len (mid))
            SingleRangeArgSet {
                partition_len: part_len,
                download_range: Some(mid_range),
            },
            // oversize range len (mid))
            SingleRangeArgSet {
                partition_len: part_len + extra,
                download_range: Some(mid_range),
            },
            // exact range len (end)
            SingleRangeArgSet {
                partition_len: part_len,
                download_range: Some(end_range),
            },
            // oversize range len (end)
            SingleRangeArgSet {
                partition_len: part_len + extra,
                download_range: Some(end_range),
            },
        ]
    }

    #[tokio::test]
    async fn download_single_range() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        const PARALLEL: usize = 2;

        let data = get_random_data(DATA_LEN);

        for args in single_range_args(DATA_LEN) {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));

            let mut body = download(
                args.download_range.map(|r| (r.0..r.1).into()),
                PARALLEL.try_into().unwrap(),
                args.partition_len.try_into().unwrap(),
                mock.clone(),
            )
            .await?
            .into_body();
            let downloaded_data = body.buffer_all().await?;

            assert_eq!(
                &downloaded_data[..],
                match args.download_range {
                    Some(r) => &data[r.0..r.1],
                    None => &data[..],
                }
            );
            assert_eq!(mock.invocations.lock().await.len(), 1);
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_single_range() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        const PARALLEL: usize = 2;

        let data = get_random_data(DATA_LEN);
        let mut buffer = [0; DATA_LEN];

        for SingleRangeArgSet {
            partition_len,
            download_range,
        } in single_range_args(DATA_LEN)
        {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));
            for elem in buffer.iter_mut() {
                *elem = 0;
            }
            let download_len = download_range.map_or(DATA_LEN, |r| r.1 - r.0);
            let dst = &mut buffer[..download_len];

            let (_, _, copied) = download_into(
                dst,
                download_range.map(|r| (r.0..r.1).into()),
                PARALLEL.try_into().unwrap(),
                partition_len.try_into().unwrap(),
                mock.clone(),
            )
            .await?;

            assert_eq!(copied, download_len);
            assert_eq!(dst, download_range.map_or(&data[..], |r| &data[r.0..r.1]));
            assert_eq!(mock.invocations.lock().await.len(), 1);
        }

        Ok(())
    }

    struct MultiRangeArgSet {
        pub parallel: usize,
        pub partition_len: usize,
        pub download_range: Option<(usize, usize)>,
        pub expected_parts: usize,
    }
    fn multi_range_args(data_len: usize) -> impl IntoIterator<Item = MultiRangeArgSet> {
        let offset = data_len / 9;
        let range_len = data_len / 9;

        let mut combos = Vec::new();
        for parallel in [1, 4] {
            for blob_range in [
                (0, range_len),
                (offset, offset + range_len),
                (data_len - range_len, data_len),
            ] {
                for (partition_len, download_range) in [
                    (data_len - 1, None),              // barely smaller
                    (data_len / 2, None),              // half size
                    (data_len / 41, None),             // oddball size
                    (range_len - 1, Some(blob_range)), // barely smaller, range
                    (range_len / 2, Some(blob_range)), // half size, range
                    (data_len / 41, Some(blob_range)), // oddball size, range
                ] {
                    let expected_parts = match download_range {
                        Some((start, end)) => (end - start).div_ceil(partition_len),
                        None => data_len.div_ceil(partition_len),
                    };
                    combos.push(MultiRangeArgSet {
                        parallel,
                        partition_len,
                        download_range,
                        expected_parts,
                    });
                }
            }
        }

        combos
    }

    #[tokio::test]
    async fn download_multi_range() -> AzureResult<()> {
        const DATA_LEN: usize = 4096;

        let data = get_random_data(DATA_LEN);

        for args in multi_range_args(DATA_LEN) {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));

            let mut body = download(
                args.download_range.map(|r| (r.0..r.1).into()),
                args.parallel.try_into().unwrap(),
                args.partition_len.try_into().unwrap(),
                mock.clone(),
            )
            .await?
            .into_body();
            let downloaded_data = body.buffer_all().await?;

            assert_eq!(
                downloaded_data.len(),
                args.download_range
                    .map_or(DATA_LEN, |range| range.1 - range.0),
                "Data mismatch. partition_len={}. download_range={:?}, expected_parts={}",
                args.partition_len,
                args.download_range,
                args.expected_parts
            );
            assert_eq!(
                &downloaded_data[..],
                match args.download_range {
                    Some(r) => &data[r.0..r.1],
                    None => &data[..],
                },
                "Data mismatch. partition_len={}. download_range={:?}, expected_parts={}",
                args.partition_len,
                args.download_range,
                args.expected_parts
            );
            assert_eq!(
                mock.invocations.lock().await.len(),
                args.expected_parts,
                "Unexpected invocation count. partition_len={}. download_range={:?}, expected_parts={}",
                args.partition_len,
                args.download_range,
                args.expected_parts);
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_multi_range() -> AzureResult<()> {
        const DATA_LEN: usize = 4096;

        let data = get_random_data(DATA_LEN);
        let mut buffer = [0; DATA_LEN];

        for MultiRangeArgSet {
            parallel,
            partition_len,
            download_range,
            expected_parts,
        } in multi_range_args(DATA_LEN)
        {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));
            for elem in buffer.iter_mut() {
                *elem = 0;
            }
            let download_len = download_range.map_or(DATA_LEN, |r| r.1 - r.0);
            let dst = &mut buffer[..download_len];

            let (_, _, copied) = download_into(
                dst,
                download_range.map(|r| (r.0..r.1).into()),
                parallel.try_into().unwrap(),
                partition_len.try_into().unwrap(),
                mock.clone(),
            )
            .await?;

            assert_eq!(
                copied, download_len,
                "Data mismatch. partition_len={}. download_range={:?}, expected_parts={}",
                partition_len, download_range, expected_parts
            );
            assert_eq!(
                dst,
                download_range.map_or(&data[..], |r| &data[r.0..r.1]),
                "Data mismatch. partition_len={}. download_range={:?}, expected_parts={}",
                partition_len,
                download_range,
                expected_parts
            );
            assert_eq!(
                mock.invocations.lock().await.len(),
                expected_parts,
                "Unexpected invocation count. partition_len={}. download_range={:?}, expected_parts={}",
                partition_len,
                download_range,
                expected_parts);
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_ranges_parallel_maintain_order() -> AzureResult<()> {
        let segments: usize = 20;
        let partition_size = NonZero::new(3).unwrap();
        let parallel = NonZero::new(16).unwrap();
        let data_size: usize = partition_size.get() * segments;

        let data = get_random_data(data_size);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                delay_millis_range: Some(1..5),
                ..Default::default()
            }),
        ));

        let mut body = download(None, parallel, partition_size, mock.clone())
            .await?
            .into_body();
        let downloaded_data = body.buffer_all().await?;

        assert_eq!(downloaded_data[..], data[..]);
        assert_eq!(mock.invocations.lock().await.len(), segments);

        Ok(())
    }

    #[tokio::test]
    async fn download_empty_resource() -> AzureResult<()> {
        let parallel = NonZero::new(1).unwrap();
        let partition_len = NonZero::new(MB).unwrap();
        let data = get_random_data(0);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));

        let mut body = download(None, parallel, partition_len, mock.clone())
            .await?
            .into_body();
        let downloaded_data = body.buffer_all().await?;

        assert_eq!(downloaded_data.len(), 0);

        Ok(())
    }

    #[tokio::test]
    async fn download_into_empty_resource() -> AzureResult<()> {
        let parallel = NonZero::new(1).unwrap();
        let partition_len = NonZero::new(MB).unwrap();
        let data = get_random_data(0);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));

        let (_, _, copied) =
            download_into(&mut [0; 1024], None, parallel, partition_len, mock.clone()).await?;

        assert_eq!(copied, 0);

        Ok(())
    }

    #[tokio::test]
    async fn download_etag_lock() -> AzureResult<()> {
        let configured_etag = Some(Etag::from("some_etag"));
        let data_len: usize = 1024;
        let partition_len = NonZero::new(data_len / 4).unwrap();
        let parallel = NonZero::new(2).unwrap();

        let data = get_random_data(data_len);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                etag: configured_etag.clone(),
                ..Default::default()
            }),
        ));

        download(None, parallel, partition_len, mock.clone())
            .await?
            .into_body()
            .collect()
            .await?;

        let mut invocations: VecDeque<_> = mock.invocations.lock().await.iter().cloned().collect();

        // Assert first request doesn't supply a lock, as it hasn't received a tag to lock on yet.
        match invocations.pop_front().unwrap() {
            MockPartitionedDownloadBehaviorInvocation::TransferRange(_, received_etag) => {
                assert_eq!(received_etag, None)
            }
        };

        // Assert subsequent requests supply the correct lock.
        assert!(!invocations.is_empty());
        match invocations.pop_front().unwrap() {
            MockPartitionedDownloadBehaviorInvocation::TransferRange(_, received_etag) => {
                assert_eq!(received_etag, configured_etag)
            }
        };

        Ok(())
    }

    #[tokio::test]
    async fn download_into_etag_lock() -> AzureResult<()> {
        let configured_etag = Some(Etag::from("some_etag"));
        const DATA_LEN: usize = 1024;
        let partition_len = NonZero::new(DATA_LEN / 4).unwrap();
        let parallel = NonZero::new(2).unwrap();

        let data = get_random_data(DATA_LEN);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                etag: configured_etag.clone(),
                ..Default::default()
            }),
        ));

        download_into(
            &mut [0; DATA_LEN],
            None,
            parallel,
            partition_len,
            mock.clone(),
        )
        .await?;

        let mut invocations: VecDeque<_> = mock.invocations.lock().await.iter().cloned().collect();

        // Assert first request doesn't supply a lock, as it hasn't received a tag to lock on yet.
        match invocations.pop_front().unwrap() {
            MockPartitionedDownloadBehaviorInvocation::TransferRange(_, received_etag) => {
                assert_eq!(received_etag, None)
            }
        };

        // Assert subsequent requests supply the correct lock.
        assert!(!invocations.is_empty());
        match invocations.pop_front().unwrap() {
            MockPartitionedDownloadBehaviorInvocation::TransferRange(_, received_etag) => {
                assert_eq!(received_etag, configured_etag)
            }
        };

        Ok(())
    }

    #[tokio::test]
    async fn download_fails_on_etag_update() -> AzureResult<()> {
        let configured_etag_1 = Some(Etag::from("some_etag"));
        let configured_etag_2 = Some(Etag::from("another_etag"));
        let data_len: usize = 2048;
        let total_partitions = 8;
        let partition_len = NonZero::new(data_len / total_partitions).unwrap();
        let parallel = NonZero::new(1).unwrap();

        let individual_request_delay_ms = 5;
        let etag_edit_delay_ms = individual_request_delay_ms * total_partitions as u64 / 2;

        let data = get_random_data(data_len);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                etag: configured_etag_1.clone(),
                delay_millis_range: Some(
                    individual_request_delay_ms..individual_request_delay_ms + 1,
                ),
                ..Default::default()
            }),
        ));

        let (download_result, _) = futures::future::join(
            async {
                download(None, parallel, partition_len, mock.clone())
                    .await?
                    .into_body()
                    .collect()
                    .await
            },
            async {
                sleep(Duration::from_millis(etag_edit_delay_ms)).await;
                *mock.clone().etag.lock().await = configured_etag_2;
            },
        )
        .await;

        assert!(download_result.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn download_into_fails_on_etag_update() -> AzureResult<()> {
        let configured_etag_1 = Some(Etag::from("some_etag"));
        let configured_etag_2 = Some(Etag::from("another_etag"));
        const DATA_LEN: usize = 2048;
        let total_partitions = 8;
        let partition_len = NonZero::new(DATA_LEN / total_partitions).unwrap();
        let parallel = NonZero::new(1).unwrap();

        let individual_request_delay_ms = 5;
        let etag_edit_delay_ms = individual_request_delay_ms * total_partitions as u64 / 2;

        let data = get_random_data(DATA_LEN);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                etag: configured_etag_1.clone(),
                delay_millis_range: Some(
                    individual_request_delay_ms..individual_request_delay_ms + 1,
                ),
                ..Default::default()
            }),
        ));

        let (download_result, _) = futures::future::join(
            download_into(
                &mut [0; DATA_LEN],
                None,
                parallel,
                partition_len,
                mock.clone(),
            ),
            async {
                sleep(Duration::from_millis(etag_edit_delay_ms)).await;
                *mock.clone().etag.lock().await = configured_etag_2;
            },
        )
        .await;

        assert!(download_result.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn download_into_insufficient_buffer() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        let data = get_random_data(DATA_LEN);
        for (buffer_len, range) in [
            (0, None),
            (DATA_LEN - 1, None),
            (DATA_LEN / 2, None),
            (0, Some(0..1)),
            (0, Some(101..102)),
            (0, Some(0..DATA_LEN)),
            (DATA_LEN - 1, Some(0..DATA_LEN)),
            (DATA_LEN / 2, Some(0..DATA_LEN / 2 + 1)),
        ] {
            let http_range = range.map(HttpRange::from);
            for parallel in [1, 8] {
                for partition_len in [DATA_LEN * 2, DATA_LEN / 8] {
                    let download_result = download_into(
                        &mut vec![0; buffer_len],
                        http_range.clone(),
                        NonZero::new(parallel).unwrap(),
                        NonZero::new(partition_len).unwrap(),
                        Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None)),
                    )
                    .await;
                    assert!(download_result.is_err(), "Expected error for buffer_len: {}, range: {:?}, parallel: {}, partition_len: {}", buffer_len, http_range, parallel, partition_len);
                }
            }
        }

        Ok(())
    }

    const GUARD: u8 = 231;
    /// Guard bytes on each side of the destination region in raw download tests.
    const GUARD_LEN: usize = 4;

    /// Runs `download_into_raw` over `destination`.
    async fn download_raw(
        destination: &mut [u8],
        range: Option<HttpRange>,
        parallel: usize,
        partition_len: usize,
        mock: Arc<MockPartitionedDownloadBehavior>,
    ) -> AzureResult<(StatusCode, Headers, usize)> {
        // SAFETY: `destination` is exclusively borrowed until the returned future completes
        // or is dropped.
        let destination =
            unsafe { RawDestination::new(destination.as_mut_ptr(), destination.len()) };
        download_into_raw(
            destination,
            range,
            NonZero::new(parallel).unwrap(),
            NonZero::new(partition_len).unwrap(),
            mock,
        )
        .await
    }

    /// A buffer of guard bytes with `len` bytes of destination between them.
    fn guarded(len: usize) -> Vec<u8> {
        vec![GUARD; GUARD_LEN + len + GUARD_LEN]
    }

    fn assert_guards_intact(buffer: &[u8]) {
        assert_eq!(buffer[..GUARD_LEN], [GUARD; GUARD_LEN]);
        assert_eq!(buffer[buffer.len() - GUARD_LEN..], [GUARD; GUARD_LEN]);
    }

    #[tokio::test]
    async fn download_into_raw_single_range() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        const PARALLEL: usize = 2;

        let data = get_random_data(DATA_LEN);

        for SingleRangeArgSet {
            partition_len,
            download_range,
        } in single_range_args(DATA_LEN)
        {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));
            let download_len = download_range.map_or(DATA_LEN, |r| r.1 - r.0);
            let mut buffer = guarded(download_len);

            let (_, _, copied) = download_raw(
                &mut buffer[GUARD_LEN..GUARD_LEN + download_len],
                download_range.map(|r| (r.0..r.1).into()),
                PARALLEL,
                partition_len,
                mock.clone(),
            )
            .await?;

            assert_eq!(copied, download_len);
            assert_eq!(
                &buffer[GUARD_LEN..GUARD_LEN + download_len],
                download_range.map_or(&data[..], |r| &data[r.0..r.1])
            );
            assert_guards_intact(&buffer);
            assert_eq!(mock.invocations.lock().await.len(), 1);
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_multi_range() -> AzureResult<()> {
        const DATA_LEN: usize = 4096;

        let data = get_random_data(DATA_LEN);

        for MultiRangeArgSet {
            parallel,
            partition_len,
            download_range,
            expected_parts,
        } in multi_range_args(DATA_LEN)
        {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(
                data.clone(),
                Some(MockOptions {
                    etag: Some(Etag::from("some_etag")),
                    ..Default::default()
                }),
            ));
            let download_len = download_range.map_or(DATA_LEN, |r| r.1 - r.0);
            let mut buffer = guarded(download_len);

            let (_, _, copied) = download_raw(
                &mut buffer[GUARD_LEN..GUARD_LEN + download_len],
                download_range.map(|r| (r.0..r.1).into()),
                parallel,
                partition_len,
                mock.clone(),
            )
            .await?;

            assert_eq!(
                copied, download_len,
                "partition_len={partition_len}. download_range={download_range:?}"
            );
            assert_eq!(
                &buffer[GUARD_LEN..GUARD_LEN + download_len],
                download_range.map_or(&data[..], |r| &data[r.0..r.1]),
                "partition_len={partition_len}. download_range={download_range:?}"
            );
            assert_guards_intact(&buffer);
            assert_eq!(
                mock.invocations.lock().await.len(),
                expected_parts,
                "partition_len={partition_len}. download_range={download_range:?}"
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_short_final_chunk_and_open_ended_range() -> AzureResult<()> {
        const DATA_LEN: usize = 45;
        let data = get_random_data(DATA_LEN);

        for (range, expected) in [
            (None, &data[..]),
            (Some(HttpRange::from_offset(11)), &data[11..]),
            (Some(HttpRange::new(11, 1000)), &data[11..]),
            (Some(HttpRange::new(11, 30)), &data[11..41]),
        ] {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(
                data.clone(),
                Some(MockOptions {
                    etag: Some(Etag::from("some_etag")),
                    ..Default::default()
                }),
            ));
            let mut buffer = guarded(expected.len());

            let (_, _, copied) = download_raw(
                &mut buffer[GUARD_LEN..GUARD_LEN + expected.len()],
                range,
                3,
                7,
                mock,
            )
            .await?;

            assert_eq!(copied, expected.len());
            assert_eq!(&buffer[GUARD_LEN..GUARD_LEN + expected.len()], expected);
            assert_guards_intact(&buffer);
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_empty_resource() -> AzureResult<()> {
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            get_random_data(0),
            None,
        ));
        let mut buffer = guarded(8);

        let (_, _, copied) = download_raw(
            &mut buffer[GUARD_LEN..GUARD_LEN + 8],
            None,
            1,
            MB,
            mock.clone(),
        )
        .await?;

        assert_eq!(copied, 0);
        assert_eq!(buffer, guarded(8));

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_etag_lock() -> AzureResult<()> {
        let configured_etag = Some(Etag::from("some_etag"));
        const DATA_LEN: usize = 1024;

        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            get_random_data(DATA_LEN),
            Some(MockOptions {
                etag: configured_etag.clone(),
                ..Default::default()
            }),
        ));

        download_raw(&mut [0; DATA_LEN], None, 2, DATA_LEN / 4, mock.clone()).await?;

        let invocations = mock.invocations.lock().await.clone();
        assert_eq!(invocations.len(), 4);
        for (i, invocation) in invocations.into_iter().enumerate() {
            let MockPartitionedDownloadBehaviorInvocation::TransferRange(_, received_etag) =
                invocation;
            // The first request has no ETag to lock on yet.
            assert_eq!(
                received_etag,
                (i != 0).then(|| configured_etag.clone().unwrap())
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_requires_etag_for_multiple_ranges() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            get_random_data(DATA_LEN),
            None,
        ));
        let mut buffer = guarded(DATA_LEN);

        download_raw(
            &mut buffer[GUARD_LEN..GUARD_LEN + DATA_LEN],
            None,
            2,
            DATA_LEN / 4,
            mock.clone(),
        )
        .await
        .unwrap_err();

        assert_eq!(buffer, guarded(DATA_LEN));
        assert_eq!(mock.invocations.lock().await.len(), 1);

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_fails_on_etag_update() -> AzureResult<()> {
        const DATA_LEN: usize = 2048;
        let total_partitions = 8;
        let individual_request_delay_ms = 5;
        let etag_edit_delay_ms = individual_request_delay_ms * total_partitions as u64 / 2;

        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            get_random_data(DATA_LEN),
            Some(MockOptions {
                etag: Some(Etag::from("some_etag")),
                delay_millis_range: Some(
                    individual_request_delay_ms..individual_request_delay_ms + 1,
                ),
                ..Default::default()
            }),
        ));

        let (download_result, _) = futures::future::join(
            download_raw(
                &mut [0; DATA_LEN],
                None,
                1,
                DATA_LEN / total_partitions,
                mock.clone(),
            ),
            async {
                sleep(Duration::from_millis(etag_edit_delay_ms)).await;
                *mock.etag.lock().await = Some(Etag::from("another_etag"));
            },
        )
        .await;

        assert!(download_result.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_insufficient_buffer_writes_nothing() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        let data = get_random_data(DATA_LEN);
        for (buffer_len, range) in [
            (0, None),
            (DATA_LEN - 1, None),
            (DATA_LEN / 2, None),
            (0, Some(0..1)),
            (0, Some(101..102)),
            (0, Some(0..DATA_LEN)),
            (DATA_LEN - 1, Some(0..DATA_LEN)),
            (DATA_LEN / 2, Some(0..DATA_LEN / 2 + 1)),
        ] {
            let http_range = range.map(HttpRange::from);
            for parallel in [1, 8] {
                for partition_len in [DATA_LEN * 2, DATA_LEN / 8] {
                    let mut buffer = guarded(buffer_len);
                    let result = download_raw(
                        &mut buffer[GUARD_LEN..GUARD_LEN + buffer_len],
                        http_range.clone(),
                        parallel,
                        partition_len,
                        Arc::new(MockPartitionedDownloadBehavior::new(
                            data.clone(),
                            Some(MockOptions {
                                etag: Some(Etag::from("some_etag")),
                                ..Default::default()
                            }),
                        )),
                    )
                    .await;
                    assert!(result.is_err(), "Expected error for buffer_len: {buffer_len}, range: {http_range:?}, parallel: {parallel}, partition_len: {partition_len}");
                    assert_eq!(buffer, guarded(buffer_len));
                }
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_rejects_invalid_ranges_and_destinations() -> AzureResult<()> {
        const DATA_LEN: usize = 1024;
        let data = get_random_data(DATA_LEN);

        // Rejected before any request is made.
        for range in [
            HttpRange::new(u64::MAX, 19),
            HttpRange::new(usize::MAX as u64 - 4, 10),
        ] {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None));
            let mut buffer = guarded(DATA_LEN);
            download_raw(
                &mut buffer[GUARD_LEN..GUARD_LEN + DATA_LEN],
                Some(range.clone()),
                2,
                128,
                mock.clone(),
            )
            .await
            .unwrap_err();
            assert_eq!(buffer, guarded(DATA_LEN), "{range:?}");
            assert!(mock.invocations.lock().await.is_empty(), "{range:?}");
        }

        // Rejected after the service reports the range is empty or beyond the blob.
        for range in [
            HttpRange::new(0, 0),
            HttpRange::new(DATA_LEN as u64, 1),
            HttpRange::from_offset(DATA_LEN as u64 + 1),
            HttpRange::from_offset(u64::MAX),
        ] {
            let mut buffer = guarded(DATA_LEN);
            download_raw(
                &mut buffer[GUARD_LEN..GUARD_LEN + DATA_LEN],
                Some(range.clone()),
                2,
                128,
                Arc::new(MockPartitionedDownloadBehavior::new(data.clone(), None)),
            )
            .await
            .unwrap_err();
            assert_eq!(buffer, guarded(DATA_LEN), "{range:?}");
        }

        // A null destination is never written to, and nothing is requested.
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(data, None));
        // SAFETY: The null pointer is rejected before it is used.
        let destination = unsafe { RawDestination::new(std::ptr::null_mut(), 0) };
        download_into_raw(
            destination,
            None,
            NonZero::new(2).unwrap(),
            NonZero::new(128).unwrap(),
            mock.clone(),
        )
        .await
        .unwrap_err();
        assert!(mock.invocations.lock().await.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_rejects_invalid_responses() -> AzureResult<()> {
        const DATA_LEN: usize = 30;
        const PARTITION_LEN: usize = 7;
        let data = get_random_data(DATA_LEN);

        for kind in [
            MockFaultKind::WrongRange,
            MockFaultKind::OverflowingRange,
            MockFaultKind::WrongTotal,
            MockFaultKind::WrongLength,
            MockFaultKind::WrongStatus,
            MockFaultKind::WrongEtag,
            MockFaultKind::MissingContentRange,
            MockFaultKind::ShortBody,
            MockFaultKind::LongBody,
            MockFaultKind::TransferError,
            MockFaultKind::BodyError,
            MockFaultKind::Panic,
        ] {
            // The first range is the initial response, and the second is a later range request.
            for start in [0, PARTITION_LEN] {
                let mock = Arc::new(MockPartitionedDownloadBehavior::new(
                    data.clone(),
                    Some(MockOptions {
                        etag: Some(Etag::from("some_etag")),
                        fault: Some(MockFault { start, kind }),
                        ..Default::default()
                    }),
                ));
                let mut buffer = guarded(DATA_LEN);

                let error = download_raw(
                    &mut buffer[GUARD_LEN..GUARD_LEN + DATA_LEN],
                    None,
                    2,
                    PARTITION_LEN,
                    mock.clone(),
                )
                .await
                .unwrap_err();

                let context = format!("start={start}");
                if kind == MockFaultKind::Panic && start == PARTITION_LEN {
                    assert!(error.to_string().contains("panicked"), "{context}");
                }
                assert_guards_intact(&buffer);
                // Metadata problems are found before any of that range's body is copied. The
                // initial response defines the ETag, so a changed ETag there is only found
                // when the later, ETag-locked requests fail.
                let body_fault = matches!(
                    kind,
                    MockFaultKind::ShortBody
                        | MockFaultKind::LongBody
                        | MockFaultKind::BodyError
                        | MockFaultKind::Panic
                );
                let etag_defined_by_initial = kind == MockFaultKind::WrongEtag && start == 0;
                if !body_fault && !etag_defined_by_initial {
                    let region = GUARD_LEN + start..GUARD_LEN + start + PARTITION_LEN;
                    assert_eq!(buffer[region], [GUARD; PARTITION_LEN], "{context}");
                }
                assert_eq!(mock.stats.active.load(Ordering::SeqCst), 0, "{context}");
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_drains_started_workers_before_returning_an_error() -> AzureResult<()>
    {
        const DATA_LEN: usize = 30;
        const PARTITION_LEN: usize = 7;
        let data = get_random_data(DATA_LEN);
        // The initial range is held back while the second range fails immediately.
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                etag: Some(Etag::from("some_etag")),
                fault: Some(MockFault {
                    start: PARTITION_LEN,
                    kind: MockFaultKind::TransferError,
                }),
                pause: Some(MockPause::Start(0)),
                ..Default::default()
            }),
        ));
        let mut buffer = guarded(DATA_LEN);

        let mut download = Box::pin(download_raw(
            &mut buffer[GUARD_LEN..GUARD_LEN + DATA_LEN],
            None,
            2,
            PARTITION_LEN,
            mock.clone(),
        ));
        tokio::time::timeout(Duration::from_millis(100), &mut download)
            .await
            .expect_err("The error must not be returned while a started worker is running.");
        assert_eq!(mock.stats.active.load(Ordering::SeqCst), 1);

        mock.stats.release();
        download.await.unwrap_err();

        // No further ranges were requested, and the started worker finished its range.
        assert_eq!(mock.invocations.lock().await.len(), 2);
        assert_eq!(mock.stats.active.load(Ordering::SeqCst), 0);
        assert_eq!(
            buffer[GUARD_LEN..GUARD_LEN + PARTITION_LEN],
            data[..PARTITION_LEN]
        );
        assert_guards_intact(&buffer);

        Ok(())
    }

    #[tokio::test]
    async fn download_into_raw_bounds_concurrency() -> AzureResult<()> {
        let parallel = 4;
        let segments = 20;
        let partition_len = 3;
        let data = get_random_data(partition_len * segments);
        let mock = Arc::new(MockPartitionedDownloadBehavior::new(
            data.clone(),
            Some(MockOptions {
                etag: Some(Etag::from("some_etag")),
                delay_millis_range: Some(1..4),
                ..Default::default()
            }),
        ));
        let mut buffer = vec![0; data.len()];

        download_raw(&mut buffer, None, parallel, partition_len, mock.clone()).await?;

        assert_eq!(buffer, data);
        assert_eq!(mock.invocations.lock().await.len(), segments);
        let max_active = mock.stats.max_active.load(Ordering::SeqCst);
        assert!(
            (2..=parallel).contains(&max_active),
            "max_active={max_active}"
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn download_into_raw_cancellation_prevents_late_writes() -> AzureResult<()> {
        const DATA_LEN: usize = 30;
        for _ in 0..10 {
            let mock = Arc::new(MockPartitionedDownloadBehavior::new(
                get_random_data(DATA_LEN),
                Some(MockOptions {
                    etag: Some(Etag::from("some_etag")),
                    pause: Some(MockPause::All),
                    ..Default::default()
                }),
            ));
            let mut buffer = guarded(DATA_LEN);

            let mut download = Box::pin(download_raw(
                &mut buffer[GUARD_LEN..GUARD_LEN + DATA_LEN],
                None,
                2,
                7,
                mock.clone(),
            ));
            // Both workers are now waiting for their response bodies.
            tokio::select! {
                _ = &mut download => panic!("The download finished while bodies were paused."),
                _ = async { while mock.stats.paused_count() < 2 { tokio::task::yield_now().await } } => {}
            }

            // Destroy the future, then immediately reuse the destination while the HTTP
            // bodies are still pending.
            drop(download);
            buffer.fill(99);

            // The detached workers now read their bodies, and must not write them.
            mock.stats.release();
            tokio::time::timeout(Duration::from_secs(5), async {
                while mock.stats.active.load(Ordering::SeqCst) != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("Detached workers did not finish.");
            assert_eq!(buffer, vec![99; GUARD_LEN + DATA_LEN + GUARD_LEN]);
        }

        Ok(())
    }

    trait BytesTryStreamExt {
        async fn buffer_all(&mut self) -> AzureResult<Vec<u8>>;
    }
    impl<S> BytesTryStreamExt for S
    where
        S: ?Sized + Stream<Item = AzureResult<Bytes>> + Unpin,
    {
        async fn buffer_all(&mut self) -> AzureResult<Vec<u8>> {
            let mut buffer = Vec::<u8>::new();
            while let Some(bytes) = self.try_next().await? {
                buffer.extend_from_slice(&bytes);
            }

            Ok(buffer)
        }
    }

    fn get_random_data(len: usize) -> Vec<u8> {
        let mut data: Vec<u8> = vec![0; len];
        rand::fill(&mut data[..]);
        data
    }
}
