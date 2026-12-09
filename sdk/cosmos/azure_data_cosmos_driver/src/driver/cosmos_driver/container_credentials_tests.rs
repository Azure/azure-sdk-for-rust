// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{CosmosDriver, OperationOverrides};
use crate::{
    driver::{
        dataflow::{mocks::MockLeaf, OperationPlan, Pipeline},
        CosmosDriverRuntimeBuilder,
    },
    error::status_codes::CLIENT_BAD_REQUEST,
    models::{
        AccountReference, ContainerProperties, ContainerReference, CosmosOperation,
        DatabaseReference, PartitionKey, ResourceType,
    },
    options::{
        ConnectionPoolOptions, DriverOptions, OperationOptions, PartitionFailoverOptions,
        PartitionTopologyCacheMode, PlanOptions,
    },
    pipeline::transport::{
        cosmos_transport_client::{HttpRequest, HttpResponse, TransportClient, TransportError},
        generate_authorization,
        http_client_factory::{HttpClientConfig, HttpClientFactory},
        AuthorizationContext,
    },
};
use async_trait::async_trait;
use azure_core::{
    credentials::{AccessToken, TokenCredential, TokenRequestOptions},
    http::{headers::Headers, Method},
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use url::Url;

const ENDPOINT: &str = "https://test.documents.azure.com/";
const CONTAINER: &[u8] =
    br#"{"id":"items","_rid":"-NY+AJoR+cc=","partitionKey":{"paths":["/pk"],"version":2}}"#;

#[derive(Debug)]
struct CountingCredential {
    token: &'static str,
    calls: AtomicUsize,
}

#[async_trait]
impl TokenCredential for CountingCredential {
    async fn get_token(
        &self,
        _: &[&str],
        _: Option<TokenRequestOptions<'_>>,
    ) -> azure_core::Result<AccessToken> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(AccessToken::new(
            self.token,
            azure_core::time::OffsetDateTime::now_utc() + azure_core::time::Duration::hours(1),
        ))
    }
}

fn token_account(token: &'static str) -> (AccountReference, Arc<CountingCredential>) {
    let credential = Arc::new(CountingCredential {
        token,
        calls: AtomicUsize::new(0),
    });
    (
        AccountReference::with_credential(Url::parse(ENDPOINT).unwrap(), credential.clone()),
        credential,
    )
}

#[derive(Debug, Default)]
struct RecordingTransport {
    requests: Mutex<Vec<HttpRequest>>,
    container_gate: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
    container_started: tokio::sync::Notify,
}

#[async_trait]
impl TransportClient for RecordingTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests.lock().unwrap().push(request.clone());
        let mut headers = Headers::new();
        let body = if request.url.path() == "/" {
            super::tests::ACCOUNT_PROPERTIES_PAYLOAD.as_bytes().to_vec()
        } else if request.url.path().ends_with("/pkranges") {
            headers.insert("etag", "ranges");
            if request
                .headers
                .get_optional_str(&"if-none-match".into())
                .is_some()
            {
                return Ok(HttpResponse {
                    status: 304,
                    headers,
                    body: Vec::new(),
                });
            }
            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"FF"}],"_count":1}"#.to_vec()
        } else if request.method == Method::Get {
            let gate = self.container_gate.lock().unwrap().take();
            self.container_started.notify_one();
            if let Some(gate) = gate {
                gate.await.unwrap();
            }
            CONTAINER.to_vec()
        } else {
            Vec::new()
        };
        Ok(HttpResponse {
            status: if request.method == Method::Delete {
                204
            } else {
                200
            },
            headers,
            body,
        })
    }
}

#[derive(Debug)]
struct RecordingFactory(Arc<RecordingTransport>);

impl HttpClientFactory for RecordingFactory {
    fn build(
        &self,
        _: &ConnectionPoolOptions,
        _: HttpClientConfig,
    ) -> crate::error::Result<Arc<dyn TransportClient>> {
        Ok(self.0.clone())
    }
}

fn container(account: AccountReference, rid: &str) -> ContainerReference {
    let properties: ContainerProperties = serde_json::from_slice(CONTAINER).unwrap();
    ContainerReference::new(
        account,
        "db",
        "-NY+AA==",
        "items",
        rid.to_owned(),
        &properties,
    )
}

async fn assert_authorization(
    request: &HttpRequest,
    account: &AccountReference,
    context: AuthorizationContext,
) {
    let date = request.headers.get_str(&"x-ms-date".into()).unwrap();
    let expected = generate_authorization(account.auth(), &context, date)
        .await
        .unwrap();
    assert_eq!(
        request.headers.get_str(&"authorization".into()).unwrap(),
        expected,
    );
}

#[tokio::test]
async fn shared_name_and_rid_cache_use_executing_credentials() {
    let key = |value| AccountReference::with_account_key(Url::parse(ENDPOINT).unwrap(), value);
    for (first, second) in [
        (token_account("first").0, key("c2Vjb25k")),
        (key("dGVzdA=="), token_account("second").0),
        (key("dGVzdA=="), key("c2Vjb25k")),
        (token_account("first").0, token_account("second").0),
    ] {
        let transport = Arc::new(RecordingTransport::default());
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(Arc::new(RecordingFactory(transport.clone())))
            .build()
            .await
            .unwrap();
        let options = |account| {
            DriverOptions::builder(account)
                .with_partition_failover_options(
                    PartitionFailoverOptions::builder()
                        .with_partition_topology_cache_mode(PartitionTopologyCacheMode::Eager)
                        .build()
                        .unwrap(),
                )
                .build()
        };
        let first = runtime.create_driver(options(first)).await.unwrap();
        let second = runtime
            .create_driver(options(second.clone()))
            .await
            .unwrap();
        let (release, wait) = futures::channel::oneshot::channel();
        *transport.container_gate.lock().unwrap() = Some(wait);
        let (first_container, second_container, ()) = futures::try_join!(
            first.resolve_container_by_name("db", "items", OperationOptions::default()),
            second.resolve_container_by_name("db", "items", OperationOptions::default()),
            async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    transport.container_started.notified(),
                )
                .await
                .expect("container fetch must reach the injected transport");
                release.send(()).unwrap();
                Ok::<_, crate::error::CosmosError>(())
            },
        )
        .unwrap();
        assert_eq!(first_container.rid(), second_container.rid());
        let rid_container = second
            .resolve_container_by_rid(first_container.rid(), OperationOptions::default())
            .await
            .unwrap();
        assert!(rid_container.database_name().is_none());
        let requests = transport.requests.lock().unwrap().clone();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method == Method::Get && r.url.path().ends_with("/colls/items"))
                .count(),
            1,
            "both cache indexes must share the single metadata fill",
        );
        assert_authorization(
            requests
                .iter()
                .rfind(|r| r.url.path().ends_with("/pkranges"))
                .unwrap(),
            second.account(),
            AuthorizationContext::new(
                Method::Get,
                ResourceType::PartitionKeyRange,
                "dbs/db/colls/items",
            ),
        )
        .await;

        for reference in [second_container, rid_container] {
            let operation = CosmosOperation::delete_container(reference);
            second
                .execute_operation_direct(
                    &operation,
                    OperationOverrides::default(),
                    &OperationOptions::default(),
                )
                .await
                .unwrap();
            let request = transport.requests.lock().unwrap().last().unwrap().clone();
            assert_authorization(
                &request,
                second.account(),
                AuthorizationContext::from_paths(
                    Method::Delete,
                    ResourceType::DocumentCollection,
                    operation.resource_reference().compute_paths(),
                ),
            )
            .await;
        }

        let replacement = container(first.account().clone(), "-NY+AJoR+cY=");
        runtime
            .container_cache()
            .refresh_by_name_if_same(ENDPOINT, "db", "items", first_container.rid(), || async {
                Ok(replacement.clone())
            })
            .await
            .unwrap();
        let refreshed = second
            .refresh_container_if_recreated(&first_container, OperationOptions::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.rid(), replacement.rid());
        let operation = CosmosOperation::delete_container(first_container);
        let mut canonicalized = operation.clone();
        assert!(second
            .canonicalize_operation_container(&mut canonicalized)
            .await
            .unwrap());
        assert_eq!(canonicalized.container().unwrap().rid(), replacement.rid());
        second
            .execute_operation_direct(
                &operation,
                OperationOverrides::default(),
                &OperationOptions::default(),
            )
            .await
            .unwrap();
        let request = transport.requests.lock().unwrap().last().unwrap().clone();
        assert_authorization(
            &request,
            second.account(),
            AuthorizationContext::from_paths(
                Method::Delete,
                ResourceType::DocumentCollection,
                canonicalized.resource_reference().compute_paths(),
            ),
        )
        .await;
    }
}

#[tokio::test]
async fn foreign_endpoints_fail_before_planning_refresh_or_execution() {
    let transport = Arc::new(RecordingTransport::default());
    let runtime = CosmosDriverRuntimeBuilder::new()
        .with_http_client_factory(Arc::new(RecordingFactory(transport.clone())))
        .build()
        .await
        .unwrap();
    let (account, credential) = token_account("executing");
    let driver = CosmosDriver::new(runtime, DriverOptions::builder(account).build()).unwrap();
    let foreign = container(
        AccountReference::with_account_key(
            Url::parse("https://other.documents.azure.com/").unwrap(),
            "b3RoZXI=",
        ),
        "-NY+AJoR+cc=",
    );
    let operation = CosmosOperation::delete_container(foreign.clone());
    let error = driver
        .plan_operation(
            operation.clone(),
            &OperationOptions::default(),
            None,
            &PlanOptions::default(),
        )
        .await
        .err()
        .expect("foreign reference must fail before planning");
    assert_eq!(error.status(), CLIENT_BAD_REQUEST);
    let error = driver
        .execute_operation_direct(
            &operation,
            OperationOverrides::default(),
            &OperationOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.status(), CLIENT_BAD_REQUEST);
    let error = driver
        .refresh_container_if_recreated(&foreign, OperationOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.status(), CLIENT_BAD_REQUEST);
    let error = driver
        .resolve_all_partition_key_ranges(&foreign, false)
        .await
        .unwrap_err();
    assert_eq!(error.status(), CLIENT_BAD_REQUEST);
    for key in [PartitionKey::EMPTY, PartitionKey::from("key")] {
        let error = driver
            .resolve_partition_key_ranges_for_key(&foreign, &key, false)
            .await
            .unwrap_err();
        assert_eq!(error.status(), CLIENT_BAD_REQUEST);
    }
    for (operation, fallback) in [
        (operation, None),
        (
            CosmosOperation::read_database(DatabaseReference::from_name(
                driver.account().clone(),
                "db",
            )),
            Some(foreign.clone()),
        ),
    ] {
        let mut plan = OperationPlan::new(
            Pipeline::new(Box::new(MockLeaf::with_pages(Vec::new()))),
            Arc::new(operation),
            PlanOptions::default(),
            false,
        );
        let error = driver
            .execute_plan(&mut plan, fallback, OperationOptions::default())
            .await
            .unwrap_err();
        assert_eq!(error.status(), CLIENT_BAD_REQUEST);
        assert!(!plan.has_progressed);
    }
    #[cfg(feature = "unstable_dtx")]
    {
        use crate::models::{
            DistributedTransactionOperation, DistributedTransactionOperationKind,
            DistributedTransactionRequest, DistributedTransactionTarget,
            DistributedTransactionType,
        };
        let operation = DistributedTransactionOperation::new(
            DistributedTransactionOperationKind::Delete,
            DistributedTransactionTarget::new(foreign, "key", "item"),
        );
        let request =
            DistributedTransactionRequest::new(DistributedTransactionType::Write, vec![operation]);
        let error = driver
            .execute_distributed_transaction(request, OperationOptions::default())
            .await
            .unwrap_err();
        assert_eq!(error.status(), CLIENT_BAD_REQUEST);
    }
    assert_eq!(credential.calls.load(Ordering::SeqCst), 0);
    assert!(transport.requests.lock().unwrap().is_empty());
}
