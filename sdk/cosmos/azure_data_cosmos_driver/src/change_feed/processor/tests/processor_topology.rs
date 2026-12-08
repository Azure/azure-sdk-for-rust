// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use async_trait::async_trait;
use azure_core::http::headers::Headers;
use url::Url;

use crate::{
    change_feed::processor::{
        cancellation::RunCancellation, processor_topology::fetch_online_overlapping_ranges,
    },
    clock::Clock,
    driver::CosmosDriverRuntimeBuilder,
    models::{
        effective_partition_key::EffectivePartitionKey, AccountReference, ContainerProperties,
        ContainerReference, FeedRange,
    },
    options::{ConnectionPoolOptions, DriverOptions},
    pipeline::transport::{
        cosmos_transport_client::{HttpRequest, HttpResponse, TransportClient, TransportError},
        http_client_factory::{HttpClientConfig, HttpClientFactory},
    },
    CosmosDriver,
};

#[derive(Debug)]
struct StaticPkRangesClient {
    pkranges_body: Vec<u8>,
    pkranges_requests: AtomicUsize,
}

#[async_trait]
impl TransportClient for StaticPkRangesClient {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut headers = Headers::new();
        if request.url.path().ends_with("/pkranges") {
            self.pkranges_requests.fetch_add(1, Ordering::SeqCst);
            let etag = "\"v1\"";
            headers.insert("etag", etag);
            if request
                .headers
                .get_optional_str(&"if-none-match".into())
                .is_some_and(|value| value == etag)
            {
                return Ok(HttpResponse {
                    status: 304,
                    headers,
                    body: Vec::new(),
                });
            }
            return Ok(HttpResponse {
                status: 200,
                headers,
                body: self.pkranges_body.clone(),
            });
        }
        if request.url.path() == "/" {
            return Ok(HttpResponse {
                status: 200,
                headers,
                body: serde_json::json!({
                    "_self": "",
                    "id": "test",
                    "_rid": "test",
                    "media": "//media/",
                    "addresses": "//addresses/",
                    "_dbs": "//dbs/",
                    "readableLocations": [{"name": "East US", "databaseAccountEndpoint": "https://test-east.documents.azure.com/"}],
                    "writableLocations": [{"name": "East US", "databaseAccountEndpoint": "https://test-east.documents.azure.com/"}],
                    "enableMultipleWriteLocations": false,
                    "userConsistencyPolicy": {"defaultConsistencyLevel": "Session"},
                    "queryEngineConfiguration": "{}"
                })
                .to_string()
                .into_bytes(),
            });
        }
        Ok(HttpResponse {
            status: 200,
            headers,
            body: Vec::new(),
        })
    }
}

#[derive(Debug)]
struct StaticFactory(Arc<StaticPkRangesClient>);

impl HttpClientFactory for StaticFactory {
    fn build(
        &self,
        _pool: &ConnectionPoolOptions,
        _config: HttpClientConfig,
    ) -> crate::Result<Arc<dyn TransportClient>> {
        Ok(self.0.clone())
    }
}

async fn setup_driver(
    pkranges_body: serde_json::Value,
) -> (
    Arc<CosmosDriver>,
    ContainerReference,
    Arc<StaticPkRangesClient>,
) {
    let client = Arc::new(StaticPkRangesClient {
        pkranges_body: pkranges_body.to_string().into_bytes(),
        pkranges_requests: AtomicUsize::new(0),
    });
    let runtime = CosmosDriverRuntimeBuilder::new()
        .with_http_client_factory(Arc::new(StaticFactory(client.clone())))
        .build()
        .await
        .expect("build runtime");
    let account = AccountReference::with_account_key(
        Url::parse("https://test.documents.azure.com/").unwrap(),
        "dGVzdA==",
    );
    let driver = CosmosDriver::new(runtime, DriverOptions::builder(account.clone()).build())
        .expect("create driver");
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.initialize())
        .await
        .expect("driver.initialize timed out")
        .expect("initialize driver");

    let properties = ContainerProperties {
        id: "items".into(),
        partition_key: serde_json::from_str(r#"{"paths":["/pk"],"version":2}"#).unwrap(),
        vector_embedding_policy: None,
        system_properties: Default::default(),
    };
    let container = ContainerReference::new(
        account,
        "db",
        "-NY+AA==",
        "items",
        "-NY+AJoR+cc=",
        &properties,
    );
    (driver, container, client)
}

#[tokio::test]
async fn unrelated_splitting_range_does_not_block_online_parent_recovery() {
    let pkranges = serde_json::json!({
        "PartitionKeyRanges": [
            { "id": "10", "minInclusive": "", "maxExclusive": "20", "status": "online", "parents": ["0"] },
            { "id": "11", "minInclusive": "20", "maxExclusive": "40", "status": "online", "parents": ["0"] },
            { "id": "2", "minInclusive": "40", "maxExclusive": "FF", "status": "splitting", "parents": [] }
        ],
        "_count": 3
    });
    let (driver, container, client) = setup_driver(pkranges).await;
    let cancellation = RunCancellation::default();

    // Parent [MIN, 40) split into online children [MIN, 20) and [20, 40).
    // The unrelated range [40, FF) is still "splitting", which must not block recovery.
    let unaffected_parent = FeedRange::new(
        EffectivePartitionKey::MIN,
        EffectivePartitionKey::try_from("40").unwrap(),
    )
    .unwrap();
    let clock = Clock::default();
    let ranges = fetch_online_overlapping_ranges(
        &driver,
        &container,
        &unaffected_parent,
        &clock,
        &cancellation,
    )
    .await
    .expect("online replacement ranges for parent [MIN, 40) must succeed immediately");
    assert_eq!(
        ranges.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["10", "11"]
    );
    let requests_after_online = client.pkranges_requests.load(Ordering::SeqCst);
    assert!(
        requests_after_online >= 1,
        "expected at least one /pkranges refresh"
    );

    // By contrast, a parent overlapping the "splitting" range [40, FF) must still fail after retries.
    let splitting_parent = FeedRange::new(
        EffectivePartitionKey::try_from("40").unwrap(),
        EffectivePartitionKey::MAX,
    )
    .unwrap();
    let error = fetch_online_overlapping_ranges(
        &driver,
        &container,
        &splitting_parent,
        &clock,
        &cancellation,
    )
    .await
    .expect_err("parent overlapping a splitting range must not converge");
    assert!(
        error
            .to_string()
            .contains("topology has not converged to online replacement ranges"),
        "unexpected error: {error}"
    );
    assert!(
        client.pkranges_requests.load(Ordering::SeqCst) >= requests_after_online + 6,
        "expected 6 retry refreshes for the splitting parent"
    );
}
