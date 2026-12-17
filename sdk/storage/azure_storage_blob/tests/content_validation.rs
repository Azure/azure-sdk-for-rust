// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

mod common;

use std::{
    mem,
    num::NonZero,
    sync::{mpsc::TryRecvError, Arc},
};

use azure_core::{
    base64,
    http::{headers::Headers, policies::Policy, AsyncRawResponse, Body, Request, StatusCode},
    stream::BytesStream,
    Result,
};
use azure_core_test::{recorded, TestContext};
use azure_storage_blob::{
    models::{
        AppendBlobClientAppendBlockOptions, BlobClientDownloadOptions, BlobClientUploadOptions,
        BlockBlobClientStageBlockOptions, DownloadContentValidation,
        PageBlobClientUploadPagesOptions, UploadContentValidation,
    },
    BlobContainerClientOptions,
};
use bytes::Bytes;
use crc_fast::{CrcAlgorithm, Digest};

use crate::common::{get_blob_name, get_container_client, StorageAccount, TestPolicy};

async fn setup_with_capture(
    ctx: &TestContext,
) -> Result<(
    azure_storage_blob::BlobContainerClient,
    Arc<TestPolicy>,
    std::sync::mpsc::Receiver<Request>,
)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let test_policy = Arc::new(TestPolicy::capture(Some(tx)));

    let recording = ctx.recording();
    let client = get_container_client(
        recording,
        true,
        StorageAccount::Standard,
        Some(options_with_policies(vec![test_policy.clone()], vec![])),
    )
    .await?;

    Ok((client, test_policy, rx))
}

#[recorded::test]
async fn test_stage_block_no_options_validates(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .block_blob_client();

    let content = Bytes::from("Hello, world!");
    let content_crc = crc_inline(&content).to_le_bytes();
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .stage_block(
                b"block_id",
                content.len() as u64,
                content.clone().into(),
                None,
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&content_crc)
    );

    Ok(())
}

#[recorded::test]
async fn test_upload_pages_no_options_validates(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .page_blob_client();
    client.create(10240, None).await?;

    let content = Bytes::from(ctx.recording().random::<[u8; 512]>().to_vec());
    let content_crc = crc_inline(&content).to_le_bytes();
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .upload_pages(
                content.clone().into(),
                content.len() as u64,
                (0..content.len()).into(),
                None,
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&content_crc)
    );

    Ok(())
}

#[recorded::test]
async fn test_append_block_no_options_validates(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .append_blob_client();
    client.create(None).await?;

    let content = Bytes::from("Hello, world!");
    let content_crc = crc_inline(&content).to_le_bytes();
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .append_block(content.clone().into(), content.len() as u64, None)
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&content_crc)
    );

    Ok(())
}

#[recorded::test]
async fn test_stage_block_no_validation_options_validates(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .block_blob_client();

    let content = Bytes::from("Hello, world!");
    let content_crc = crc_inline(&content).to_le_bytes();
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .stage_block(
                b"block_id",
                content.len() as u64,
                content.clone().into(),
                Some(BlockBlobClientStageBlockOptions {
                    content_validation: None,
                    ..Default::default()
                }),
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&content_crc)
    );

    Ok(())
}

#[recorded::test]
async fn test_upload_pages_no_validation_options_validates(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .page_blob_client();
    client.create(10240, None).await?;

    let content = Bytes::from(ctx.recording().random::<[u8; 512]>().to_vec());
    let content_crc = crc_inline(&content).to_le_bytes();
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .upload_pages(
                content.clone().into(),
                content.len() as u64,
                (0..content.len()).into(),
                Some(PageBlobClientUploadPagesOptions {
                    content_validation: None,
                    ..Default::default()
                }),
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&content_crc)
    );

    Ok(())
}

#[recorded::test]
async fn test_append_block_no_validation_options_validates(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .append_blob_client();
    client.create(None).await?;

    let content = Bytes::from("Hello, world!");
    let content_crc = crc_inline(&content).to_le_bytes();
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .append_block(
                content.clone().into(),
                content.len() as u64,
                Some(AppendBlobClientAppendBlockOptions {
                    content_validation: None,
                    ..Default::default()
                }),
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&content_crc)
    );

    Ok(())
}

#[recorded::test]
async fn test_stage_block_disable_validation(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .block_blob_client();

    let content = Bytes::from("Hello, world!");
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .stage_block(
                b"block_id",
                content.len() as u64,
                content.clone().into(),
                Some(BlockBlobClientStageBlockOptions {
                    content_validation: Some(UploadContentValidation::Disabled),
                    ..Default::default()
                }),
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(request
        .headers()
        .get_str(&"x-ms-content-crc64".into())
        .is_err());
    assert!(request.headers().get_str(&"content-md5".into()).is_err());

    Ok(())
}

#[recorded::test]
async fn test_upload_pages_disable_validation(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .page_blob_client();
    client.create(10240, None).await?;

    let content = Bytes::from(ctx.recording().random::<[u8; 512]>().to_vec());
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .upload_pages(
                content.clone().into(),
                content.len() as u64,
                (0..content.len()).into(),
                Some(PageBlobClientUploadPagesOptions {
                    content_validation: Some(UploadContentValidation::Disabled),
                    ..Default::default()
                }),
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(request
        .headers()
        .get_str(&"x-ms-content-crc64".into())
        .is_err());
    assert!(request.headers().get_str(&"content-md5".into()).is_err());

    Ok(())
}

#[recorded::test]
async fn test_append_block_disable_validation(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .append_blob_client();
    client.create(None).await?;

    let content = Bytes::from("Hello, world!");
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .append_block(
                content.clone().into(),
                content.len() as u64,
                Some(AppendBlobClientAppendBlockOptions {
                    content_validation: Some(UploadContentValidation::Disabled),
                    ..Default::default()
                }),
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(request
        .headers()
        .get_str(&"x-ms-content-crc64".into())
        .is_err());
    assert!(request.headers().get_str(&"content-md5".into()).is_err());

    Ok(())
}

#[recorded::test]
async fn test_stage_block_precalculated_crc(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .block_blob_client();

    let content = Bytes::from("Hello, world!");
    // use a wrong crc to ensure that's what is passed and not an sdk-calculated one
    let precalculated_crc = [0, 1, 2, 3, 4, 5, 6, 7];
    let result;
    {
        let _test_policy_scope = test_policy.check_request_scope();
        result = client
            .stage_block(
                b"block_id",
                content.len() as u64,
                content.clone().into(),
                Some(BlockBlobClientStageBlockOptions {
                    content_validation: Some(UploadContentValidation::Crc64Nvme(Some(
                        precalculated_crc,
                    ))),
                    ..Default::default()
                }),
            )
            .await;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&precalculated_crc)
    );
    // we used a wrong crc
    assert!(result.is_err());

    Ok(())
}

#[recorded::test]
async fn test_upload_pages_precalculated_crc(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .page_blob_client();
    client.create(10240, None).await?;

    let content = Bytes::from(ctx.recording().random::<[u8; 512]>().to_vec());
    // use a wrong crc to ensure that's what is passed and not an sdk-calculated one
    let precalculated_crc = [0, 1, 2, 3, 4, 5, 6, 7];
    let result;
    {
        let _test_policy_scope = test_policy.check_request_scope();
        result = client
            .upload_pages(
                content.clone().into(),
                content.len() as u64,
                (0..content.len()).into(),
                Some(PageBlobClientUploadPagesOptions {
                    content_validation: Some(UploadContentValidation::Crc64Nvme(Some(
                        precalculated_crc,
                    ))),
                    ..Default::default()
                }),
            )
            .await;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&precalculated_crc)
    );
    // we used a wrong crc
    assert!(result.is_err());

    Ok(())
}

#[recorded::test]
async fn test_append_block_precalculated_crc(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .append_blob_client();
    client.create(None).await?;

    let content = Bytes::from("Hello, world!");
    // use a wrong crc to ensure that's what is passed and not an sdk-calculated one
    let precalculated_crc = [0, 1, 2, 3, 4, 5, 6, 7];
    let result;
    {
        let _test_policy_scope = test_policy.check_request_scope();
        result = client
            .append_block(
                content.clone().into(),
                content.len() as u64,
                Some(AppendBlobClientAppendBlockOptions {
                    content_validation: Some(UploadContentValidation::Crc64Nvme(Some(
                        precalculated_crc,
                    ))),
                    ..Default::default()
                }),
            )
            .await;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-content-crc64".into())?,
        base64::encode(&precalculated_crc)
    );
    // we used a wrong crc
    assert!(result.is_err());

    Ok(())
}

#[recorded::test]
async fn test_stage_block_streaming(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .block_blob_client();

    let data = "Hello, world!";
    let content = Body::SeekableStream(Box::new(BytesStream::from(Bytes::from(data))));
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .stage_block(b"block_id", data.len() as u64, content.into(), None)
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-structured-body".into())?,
        "XSM/1.0; properties=crc64"
    );
    assert!(request
        .headers()
        .get_str(&"x-ms-structured-content-length".into())
        .is_ok());

    Ok(())
}

#[recorded::test]
async fn test_upload_pages_streaming(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .page_blob_client();
    client.create(10240, None).await?;

    let data = ctx.recording().random::<[u8; 512]>().to_vec();
    let content = Body::SeekableStream(Box::new(BytesStream::from(Bytes::from(data.clone()))));
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .upload_pages(
                content.into(),
                data.len() as u64,
                (0..data.len()).into(),
                None,
            )
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-structured-body".into())?,
        "XSM/1.0; properties=crc64"
    );
    assert!(request
        .headers()
        .get_str(&"x-ms-structured-content-length".into())
        .is_ok());

    Ok(())
}

#[recorded::test]
async fn test_append_block_streaming(ctx: TestContext) -> Result<()> {
    let (container, test_policy, requests_rx) = setup_with_capture(&ctx).await?;
    let client = container
        .blob_client(&get_blob_name(ctx.recording()))
        .append_blob_client();
    client.create(None).await?;

    let data = "Hello, world!";
    let content = Body::SeekableStream(Box::new(BytesStream::from(Bytes::from(data))));
    {
        let _test_policy_scope = test_policy.check_request_scope();
        let _result = client
            .append_block(content.clone().into(), data.len() as u64, None)
            .await?;
    }

    let request = requests_rx.recv().unwrap();
    assert!(matches!(requests_rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        request.headers().get_str(&"x-ms-structured-body".into())?,
        "XSM/1.0; properties=crc64"
    );
    assert!(request
        .headers()
        .get_str(&"x-ms-structured-content-length".into())
        .is_ok());
    Ok(())
}

#[recorded::test]
async fn test_blob_download_uses_crc_header_validation(ctx: TestContext) -> Result<()> {
    let (tx, requests_rx) = std::sync::mpsc::channel();
    let test_policy = Arc::new(TestPolicy::capture(Some(tx)));
    let client = get_container_client(
        ctx.recording(),
        true,
        StorageAccount::Standard,
        Some(options_with_policies(vec![test_policy.clone()], vec![])),
    )
    .await?
    .blob_client(&get_blob_name(ctx.recording()));

    let data = "Hello, world!";
    client.upload(Bytes::from(data).into(), None).await?;

    for options in [
        // no options
        None,
        // options but no content validation specified
        Some(BlobClientDownloadOptions {
            content_validation: None,
            ..Default::default()
        }),
        // auto explicitly specified (what None resolves to)
        Some(BlobClientDownloadOptions {
            content_validation: Some(DownloadContentValidation::Auto),
            ..Default::default()
        }),
        // crc explicitly specified (the algorithm selected by Auto)
        Some(BlobClientDownloadOptions {
            content_validation: Some(DownloadContentValidation::Crc64Nvme),
            ..Default::default()
        }),
    ] {
        let _test_policy_scope = test_policy.check_request_scope();
        let download_content = client.download(options).await?.body.collect().await?;
        assert_eq!(&download_content, data);
    }

    // assert oneshot downloads used crc header (default chunks within service limit)
    let requests: Vec<_> = requests_rx.try_iter().collect();
    assert_eq!(requests.len(), 4); // expecting a oneshot per-options-loop
    for request in requests {
        assert!(request
            .headers()
            .get_as::<bool, _>(&"x-ms-range-get-content-crc64".into())?);
    }

    Ok(())
}

/// Testing the default chunk size is small enough to result in each range still using crc header validation
#[recorded::test]
async fn test_large_blob_download_uses_crc_header_validation(ctx: TestContext) -> Result<()> {
    let (tx, requests_rx) = std::sync::mpsc::channel();
    let test_policy = Arc::new(TestPolicy::capture(Some(tx)));
    let client = get_container_client(
        ctx.recording(),
        true,
        StorageAccount::Standard,
        Some(options_with_policies(vec![test_policy.clone()], vec![])),
    )
    .await?
    .blob_client(&get_blob_name(ctx.recording()));

    // larger than 4 MiB default chunking
    let data: Vec<u8> = (0..5 * 1024 * 1024)
        .map(|_| ctx.recording().random())
        .collect();
    client
        .upload(
            Bytes::from(data.clone()).into(),
            Some(BlobClientUploadOptions {
                // avoiding block ID recording issues
                partition_size: Some(NonZero::new(data.len() as u64 * 2).unwrap()),
                ..Default::default()
            }),
        )
        .await?;

    {
        let _test_policy_scope = test_policy.check_request_scope();
        let download_content = client.download(None).await?.body.collect().await?;
        assert_eq!(&download_content, &data);
    }

    // assert multipart download used crc header (default chunks within service limit)
    let requests: Vec<_> = requests_rx.try_iter().collect();
    // default chunk size should chunk this into two requests within the 4 MiB header validation limit
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(request
            .headers()
            .get_as::<bool, _>(&"x-ms-range-get-content-crc64".into())?);
    }

    Ok(())
}

/// Testing larger chunk size results in structured body even if data is within header limit
#[recorded::test]
async fn test_large_chunk_download_uses_structured_body(ctx: TestContext) -> Result<()> {
    let (tx, requests_rx) = std::sync::mpsc::channel();
    let test_policy = Arc::new(TestPolicy::capture(Some(tx)));
    let client = get_container_client(
        ctx.recording(),
        true,
        StorageAccount::Standard,
        Some(options_with_policies(vec![test_policy.clone()], vec![])),
    )
    .await?
    .blob_client(&get_blob_name(ctx.recording()));

    let data = "Hello, world!";
    client.upload(Bytes::from(data).into(), None).await?;

    {
        let _test_policy_scope = test_policy.check_request_scope();
        let download_content = client
            .download(Some(BlobClientDownloadOptions {
                partition_size: Some(NonZero::new(8 * 1024 * 1024).unwrap()),
                ..Default::default()
            }))
            .await?
            .body
            .collect()
            .await?;
        assert_eq!(&download_content, &data);
    }

    // assert oneshot download used structured body (default chunks within service limit)
    let requests: Vec<_> = requests_rx.try_iter().collect();
    assert_eq!(requests.len(), 1);
    for request in requests {
        assert_eq!(
            request.headers().get_str(&"x-ms-structured-body".into())?,
            "XSM/1.0; properties=crc64"
        );
    }

    Ok(())
}

#[recorded::test]
async fn test_download_disable_validation(ctx: TestContext) -> Result<()> {
    let (tx, requests_rx) = std::sync::mpsc::channel();
    let test_policy = Arc::new(TestPolicy::capture(Some(tx)));
    let client = get_container_client(
        ctx.recording(),
        true,
        StorageAccount::Standard,
        Some(options_with_policies(vec![test_policy.clone()], vec![])),
    )
    .await?
    .blob_client(&get_blob_name(ctx.recording()));

    let data = "Hello, world!";
    client.upload(Bytes::from(data).into(), None).await?;

    {
        let _test_policy_scope = test_policy.check_request_scope();
        let download_content = client
            .download(Some(BlobClientDownloadOptions {
                content_validation: Some(DownloadContentValidation::Disabled),
                ..Default::default()
            }))
            .await?
            .body
            .collect()
            .await?;
        assert_eq!(&download_content, &data);
    }

    // assert no validation headers
    let requests: Vec<_> = requests_rx.try_iter().collect();
    for request in requests {
        assert!(request
            .headers()
            .get_optional_str(&"x-ms-structured-body".into())
            .is_none());
        assert!(request
            .headers()
            .get_optional_str(&"x-ms-range-get-content-crc64".into())
            .is_none());
        assert!(request
            .headers()
            .get_optional_str(&"content-md5".into())
            .is_none());
    }

    Ok(())
}

#[recorded::test]
async fn test_download_header_validation_detects_mismatch(ctx: TestContext) -> Result<()> {
    let modify_crc_policy = Arc::new(TestPolicy::new(
        None,
        Some(Arc::new(|response| {
            // need to take ownership of response and deconstruct to mutate headers, but Default is not implemented
            let throwaway = AsyncRawResponse::new(
                StatusCode::InternalServerError,
                Headers::new(),
                Box::pin(BytesStream::new_empty()),
            );
            let (status, mut headers, body) = mem::replace(response, throwaway).deconstruct();
            assert!(headers
                .get_optional_str(&"x-ms-content-crc64".into())
                .is_some());
            headers.insert(
                "x-ms-content-crc64",
                base64::encode([0u8, 1, 2, 3, 4, 5, 6, 7]),
            );
            let modified_response = AsyncRawResponse::new(status, headers, Box::pin(body));
            *response = modified_response;
            Ok(())
        })),
    ));
    let client = get_container_client(
        ctx.recording(),
        true,
        StorageAccount::Standard,
        Some(options_with_policies(
            vec![modify_crc_policy.clone()],
            vec![],
        )),
    )
    .await?
    .blob_client(&get_blob_name(ctx.recording()));

    let data = "Hello, world!";
    client.upload(Bytes::from(data).into(), None).await?;

    {
        let _modify_crc_scope = modify_crc_policy.check_response_scope();
        assert!(client.download(None).await.is_err());
    }

    Ok(())
}

fn crc_inline(content: &[u8]) -> u64 {
    let mut digest = Digest::new(CrcAlgorithm::Crc64Nvme);
    digest.update(content);
    digest.finalize()
}

fn options_with_policies(
    per_call: Vec<Arc<dyn Policy>>,
    per_try: Vec<Arc<dyn Policy>>,
) -> BlobContainerClientOptions {
    BlobContainerClientOptions {
        client_options: azure_core::http::ClientOptions {
            per_call_policies: per_call,
            per_try_policies: per_try,
            ..Default::default()
        },
        ..Default::default()
    }
}
