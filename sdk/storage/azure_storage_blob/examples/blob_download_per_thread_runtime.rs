// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Download a large blob with per-thread runtimes.
//!
//! On machines with many cores and fast networks, the SDK's download workers can be limited by
//! contention in a shared multi-threaded Tokio runtime rather than by the network. This sample
//! shows how to run the workers on single-threaded runtimes instead, using only public
//! extension points. See the `per_thread_runtime` module for how it works.
//!
//! The sample uploads a blob, downloads it into a pre-allocated buffer with
//! [`BlobClient::download_into_raw()`], prints the throughput, and deletes the container. The
//! runtime setup applies the same way to [`BlobClient::download_into()`].
//!
//! # Prerequisites
//!
//! - Set `AZURE_STORAGE_ACCOUNT_NAME` to your storage account name.
//! - Sign in with `az login` (or any other credential flow supported by [`DeveloperToolsCredential`]).
//! - Optionally set `BLOB_SIZE_MIB` (default 1024) and `IO_THREADS` (default 16). Set `IO_THREADS`
//!   to `0` to use the default runtime for comparison.
//!
//! # Usage
//!
//! ```bash
//! az login
//! export AZURE_STORAGE_ACCOUNT_NAME="<your-storage-account>"
//! cargo run --release --package azure_storage_blob --example blob_download_per_thread_runtime
//! ```

mod per_thread_runtime;

use azure_core::{
    http::{ClientOptions, Url},
    Uuid,
};
use azure_identity::DeveloperToolsCredential;
use azure_storage_blob::{clients::BlobContainerClientOptions, BlobContainerClient};
use bytes::Bytes;
use per_thread_runtime::PerThreadRuntime;
use std::{env, error::Error, time::Instant};

const MIB: usize = 1024 * 1024;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let account = env::var("AZURE_STORAGE_ACCOUNT_NAME")
        .expect("Set AZURE_STORAGE_ACCOUNT_NAME environment variable");
    let size = env::var("BLOB_SIZE_MIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1024)
        * MIB;
    let io_threads = env::var("IO_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(16);

    // Install the runtimes before creating any client, because the SDK reads the runtime
    // when it first spawns a task.
    let options = if io_threads > 0 {
        Some(BlobContainerClientOptions {
            client_options: ClientOptions {
                transport: Some(PerThreadRuntime::install(io_threads)?),
                ..Default::default()
            },
            ..Default::default()
        })
    } else {
        None
    };

    let container_url = Url::parse(&format!(
        "https://{account}.blob.core.windows.net/per-thread-runtime-{}",
        Uuid::new_v4()
    ))?;
    let credential = DeveloperToolsCredential::new(None)?;
    let container_client = BlobContainerClient::new(container_url, Some(credential), options)?;
    container_client.create(None).await?;

    let blob_client = container_client.blob_client("sample.bin");
    blob_client
        .upload(Bytes::from(vec![0u8; size]).into(), None)
        .await?;

    let mut buffer = vec![0u8; size];
    let start = Instant::now();
    // SAFETY: `buffer` isn't moved or accessed until the download completes.
    let result =
        unsafe { blob_client.download_into_raw(buffer.as_mut_ptr(), buffer.len(), None) }.await?;
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "Downloaded {} MiB in {seconds:.2} s ({:.2} GiB/s) using {}",
        result.len / MIB,
        result.len as f64 / (1024.0 * MIB as f64) / seconds,
        if io_threads > 0 {
            format!("{io_threads} single-threaded runtimes")
        } else {
            "the default runtime".to_string()
        }
    );

    container_client.delete(None).await?;
    Ok(())
}
