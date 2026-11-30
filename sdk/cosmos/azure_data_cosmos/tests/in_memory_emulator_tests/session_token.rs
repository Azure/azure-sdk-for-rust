// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! End-to-end verification of **session-token flow** under Session consistency.
//!
//! These tests drive the full driver pipeline against the in-memory emulator
//! and use a [`RequestObserver`] to inspect the **outgoing** `x-ms-session-token`
//! header on each request the transport actually sees. They prove two halves of
//! the session-token contract:
//!
//! 1. **Capture** — eligible responses carry a session token, and the driver's
//!    [`SessionContainer`] cache is updated independently of the operation's
//!    effective consistency (and advances as later responses arrive).
//! 2. **Resolve** — subsequent **read** requests carry the cached token on the
//!    wire when (and only when) Session consistency is effective.
//!
//! The negative controls (Eventual consistency, session-capturing disabled,
//! empty cache) confirm the driver does *not* attach a token when it should
//! not, and the precedence test confirms a user-supplied token wins over the
//! cache verbatim (no merge).
//!
//! Unlike [`super::driver_end_to_end`], these tests assert on the request wire
//! shape rather than only response headers, so they are emulator-only (the
//! observer hook is an emulator construct). The same behavior is exercised
//! against a real account by the dual-backend tests, which compare response
//! session tokens between backends.

use std::sync::{Arc, Mutex};

use azure_core::{
    credentials::Secret,
    http::{headers::HeaderName, Method, Request, Url},
};
use azure_data_cosmos::{
    options::{QueryOptions, QueryPlanMode, Region, RoutingStrategy},
    AccountEndpoint, CosmosClientBuilder, CosmosRuntimeBuilder, FeedScope,
};
use azure_data_cosmos_driver::{
    in_memory_emulator::{
        ConsistencyLevel, ContainerConfig, InMemoryEmulatorHttpClient, RequestObserver,
        VirtualAccountConfig, VirtualRegion,
    },
    models::{AccountReference, ContainerReference, CosmosOperation, ItemReference, PartitionKey},
    options::{DriverOptions, OperationOptionsBuilder, ReadConsistencyStrategy},
    CosmosDriver,
};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};

const EMULATOR_GATEWAY_URL: &str = "https://eastus.emulator.local";
const EMULATOR_KEY: &str = "dGVzdGtleQ==";

static SESSION_TOKEN_HEADER: HeaderName = HeaderName::from_static("x-ms-session-token");

#[derive(Debug, Serialize, Deserialize)]
struct TestItem {
    id: String,
    pk: String,
    value: i64,
}

/// Snapshot of a single request observed by the emulator, capturing the method,
/// URL, and outgoing `x-ms-session-token` header (if any).
#[derive(Clone, Debug)]
struct RequestSnapshot {
    method: Method,
    url: Url,
    session_token: Option<String>,
}

impl RequestSnapshot {
    /// Returns `true` when this request targets the item data-plane path
    /// `dbs/{db}/colls/{coll}/docs[/{id}]`.
    fn is_item_request(&self) -> bool {
        let mut segments = match self.url.path_segments() {
            Some(s) => s,
            None => return false,
        };
        segments.next() == Some("dbs")
            && segments.next().is_some()
            && segments.next() == Some("colls")
            && segments.next().is_some()
            && segments.next() == Some("docs")
    }

    /// Returns `true` for a point read (`GET`) of an item.
    fn is_item_read(&self) -> bool {
        self.method == Method::Get && self.is_item_request()
    }
}

/// [`RequestObserver`] that records every request the emulator sees so tests can
/// assert on the outgoing session token. Supports draining so a test can reset
/// the log between phases.
#[derive(Debug, Default)]
struct RecordingObserver {
    snapshots: Mutex<Vec<RequestSnapshot>>,
}

impl RecordingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Returns a clone of all recorded snapshots without clearing them.
    fn snapshots(&self) -> Vec<RequestSnapshot> {
        self.snapshots
            .lock()
            .expect("recording observer lock poisoned")
            .clone()
    }

    /// Drains and discards all recorded snapshots, resetting the log.
    fn clear(&self) {
        self.snapshots
            .lock()
            .expect("recording observer lock poisoned")
            .clear();
    }

    /// Returns the single item read recorded since the last [`Self::clear`],
    /// panicking if there is not exactly one.
    fn single_item_read(&self) -> RequestSnapshot {
        let reads: Vec<RequestSnapshot> = self
            .snapshots()
            .into_iter()
            .filter(RequestSnapshot::is_item_read)
            .collect();
        assert_eq!(
            reads.len(),
            1,
            "expected exactly one item read, observed: {reads:#?}"
        );
        reads.into_iter().next().unwrap()
    }
}

impl RequestObserver for RecordingObserver {
    fn on_request(&self, request: &Request) {
        let snapshot = RequestSnapshot {
            method: request.method(),
            url: request.url().clone(),
            session_token: request
                .headers()
                .get_optional_str(&SESSION_TOKEN_HEADER)
                .map(|s| s.to_owned()),
        };
        self.snapshots
            .lock()
            .expect("recording observer lock poisoned")
            .push(snapshot);
    }
}

/// Parses the global LSN out of a V2 session token of the form
/// `{pkrange}:{version}#{globalLsn}#{region}={localLsn}` (or the bare V1 form
/// `{pkrange}:{lsn}`).
pub(crate) fn global_lsn(token: &str) -> u64 {
    let after_pkrange = token.split_once(':').map(|(_, rest)| rest).unwrap_or(token);
    let mut parts = after_pkrange.split('#');
    let first = parts.next().unwrap_or_default();
    // V2: version#globalLsn#... → the global LSN is the second `#` segment.
    // V1: just the LSN → it is the first segment.
    match parts.next() {
        Some(global) => global.parse().unwrap_or(0),
        None => first.parse().unwrap_or(0),
    }
}

/// Test harness: an emulator wired to a recording observer plus a driver and a
/// resolved container, all under Session consistency.
struct Harness {
    driver: Arc<CosmosDriver>,
    peer_driver: Arc<CosmosDriver>,
    observer: Arc<RecordingObserver>,
    container: ContainerReference,
}

impl Harness {
    async fn setup() -> Self {
        Self::setup_with_options(ConsistencyLevel::Session, None).await
    }

    async fn setup_with_options(
        account_consistency: ConsistencyLevel,
        read_consistency_strategy: Option<ReadConsistencyStrategy>,
    ) -> Self {
        let observer = RecordingObserver::new();

        let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
            "East US",
            Url::parse(EMULATOR_GATEWAY_URL).unwrap(),
        )])
        .unwrap()
        .with_consistency(account_consistency);

        let emulator = Arc::new(
            InMemoryEmulatorHttpClient::new(config).with_request_observer(observer.clone()),
        );

        let db_name = "session_db";
        let container_name = "session_coll";
        let store = emulator.store();
        store.create_database(db_name);
        store.create_container(
            db_name,
            container_name,
            serde_json::from_value(serde_json::json!({
                "paths": ["/pk"],
                "kind": "Hash",
                "version": 2,
            }))
            .unwrap(),
        );

        let runtime = emulator.runtime_builder().build().await.unwrap();
        let account = AccountReference::with_account_key(
            Url::parse(EMULATOR_GATEWAY_URL).unwrap(),
            EMULATOR_KEY,
        );
        let mut driver_options = DriverOptions::builder(account);
        if let Some(strategy) = read_consistency_strategy {
            driver_options = driver_options.with_operation_options(
                OperationOptionsBuilder::new()
                    .with_read_consistency_strategy(strategy)
                    .build(),
            );
        }
        let driver_options = driver_options.build();
        let peer_driver = runtime.create_driver(driver_options.clone()).await.unwrap();
        let driver = runtime.create_driver(driver_options).await.unwrap();

        let container = driver
            .resolve_container(
                db_name,
                container_name,
                azure_data_cosmos_driver::options::OperationOptions::default(),
            )
            .await
            .unwrap();

        Self {
            driver,
            peer_driver,
            observer,
            container,
        }
    }

    fn item_ref(&self, pk: &str, id: &str) -> ItemReference {
        ItemReference::from_name(
            &self.container,
            PartitionKey::from(pk.to_string()),
            id.to_string(),
        )
    }

    /// Creates an item and returns the session token from the response.
    async fn create(&self, pk: &str, id: &str, value: i64) -> Option<String> {
        let body = serde_json::to_vec(&TestItem {
            id: id.to_string(),
            pk: pk.to_string(),
            value,
        })
        .unwrap();
        let resp = self
            .driver
            .execute_singleton_operation(
                CosmosOperation::create_item(self.item_ref(pk, id)).with_body(body),
                OperationOptionsBuilder::new().build(),
            )
            .await
            .expect("create_item should succeed");
        resp.headers()
            .session_token
            .as_ref()
            .map(|t| t.as_str().to_string())
    }

    /// Replaces an item and returns the session token from the response.
    async fn replace(&self, pk: &str, id: &str, value: i64) -> Option<String> {
        let body = serde_json::to_vec(&TestItem {
            id: id.to_string(),
            pk: pk.to_string(),
            value,
        })
        .unwrap();
        let resp = self
            .driver
            .execute_singleton_operation(
                CosmosOperation::replace_item(self.item_ref(pk, id)).with_body(body),
                OperationOptionsBuilder::new().build(),
            )
            .await
            .expect("replace_item should succeed");
        resp.headers()
            .session_token
            .as_ref()
            .map(|t| t.as_str().to_string())
    }
}

#[tokio::test]
async fn eventual_read_response_is_captured_for_later_session_read() {
    let h = Harness::setup_with_options(ConsistencyLevel::Eventual, None).await;
    let body = serde_json::to_vec(&TestItem {
        id: "item-1".to_owned(),
        pk: "pk1".to_owned(),
        value: 1,
    })
    .unwrap();
    h.peer_driver
        .execute_singleton_operation(
            CosmosOperation::create_item(h.item_ref("pk1", "item-1")).with_body(body),
            OperationOptionsBuilder::new().build(),
        )
        .await
        .expect("peer create_item should succeed");

    h.observer.clear();
    let eventual_response = h
        .driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new()
                .with_read_consistency_strategy(ReadConsistencyStrategy::Eventual)
                .build(),
        )
        .await
        .expect("Eventual read should succeed");
    assert_eq!(
        h.observer.single_item_read().session_token,
        None,
        "Eventual read must not resolve a cached session token"
    );
    let eventual_token = eventual_response
        .headers()
        .session_token
        .as_ref()
        .expect("Eventual response should carry a session token")
        .as_str()
        .to_owned();

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new()
                .with_read_consistency_strategy(ReadConsistencyStrategy::Session)
                .build(),
        )
        .await
        .expect("Session read should succeed");
    assert_eq!(
        h.observer.single_item_read().session_token.as_deref(),
        Some(eventual_token.as_str()),
        "Session read must use the token captured from the preceding Eventual response"
    );
}

#[tokio::test]
async fn session_strategy_on_eventual_account_captures_write_token_for_read() {
    let h = Harness::setup_with_options(ConsistencyLevel::Eventual, None).await;

    h.observer.clear();
    let create_token = h
        .create("pk1", "item-1", 1)
        .await
        .expect("create should return a session token");
    let create_writes: Vec<RequestSnapshot> = h
        .observer
        .snapshots()
        .into_iter()
        .filter(|snapshot| snapshot.is_item_request() && snapshot.method == Method::Post)
        .collect();
    assert_eq!(create_writes.len(), 1);
    assert_eq!(
        create_writes[0].session_token, None,
        "read consistency must not automatically attach cached tokens to writes"
    );

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new()
                .with_read_consistency_strategy(ReadConsistencyStrategy::Session)
                .build(),
        )
        .await
        .expect("Session read should succeed");
    assert_eq!(
        h.observer.single_item_read().session_token.as_deref(),
        Some(create_token.as_str()),
        "read must carry the token captured from the preceding write"
    );
}

#[tokio::test]
async fn single_write_account_does_not_attach_cached_token_to_writes() {
    let h = Harness::setup().await;
    h.create("pk1", "item-1", 1)
        .await
        .expect("create should return a session token");

    h.observer.clear();
    h.replace("pk1", "item-1", 2)
        .await
        .expect("replace should return a session token");
    let writes: Vec<_> = h
        .observer
        .snapshots()
        .into_iter()
        .filter(|snapshot| snapshot.is_item_request() && snapshot.method == Method::Put)
        .collect();
    assert_eq!(writes.len(), 1, "expected exactly one replace request");
    assert_eq!(
        writes[0].session_token, None,
        "ordinary single-write operations must not attach cached session tokens"
    );
}

#[tokio::test]
async fn session_capturing_disabled_prevents_write_response_capture() {
    let h = Harness::setup().await;
    let body = serde_json::to_vec(&TestItem {
        id: "item-1".to_owned(),
        pk: "pk1".to_owned(),
        value: 1,
    })
    .unwrap();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::create_item(h.item_ref("pk1", "item-1")).with_body(body),
            OperationOptionsBuilder::new()
                .with_session_capturing_disabled(true)
                .build(),
        )
        .await
        .expect("create_item should succeed");

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new().build(),
        )
        .await
        .expect("read_item should succeed");
    assert_eq!(
        h.observer.single_item_read().session_token, None,
        "a response captured with automatic session management disabled must not populate the cache"
    );
}

/// A read that follows a create must carry the **cached** session token equal to
/// the create response's token, while the create write itself carries **no**
/// token (the cache was empty when it was issued).
#[tokio::test]
async fn read_after_create_sends_cached_session_token() {
    let h = Harness::setup().await;

    h.observer.clear();
    let create_token = h
        .create("pk1", "item-1", 1)
        .await
        .expect("create should return a session token");

    // The create write went out with an empty cache → no outgoing token.
    let create_writes: Vec<RequestSnapshot> = h
        .observer
        .snapshots()
        .into_iter()
        .filter(|s| s.is_item_request() && s.method == Method::Post)
        .collect();
    assert_eq!(create_writes.len(), 1, "expected exactly one create POST");
    assert_eq!(
        create_writes[0].session_token, None,
        "create issued against an empty cache must not carry a session token"
    );

    // Now read the item back; it must carry the token captured from the create.
    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new().build(),
        )
        .await
        .expect("read_item should succeed");

    let read = h.observer.single_item_read();
    assert_eq!(
        read.session_token.as_deref(),
        Some(create_token.as_str()),
        "read must carry the session token captured from the create response"
    );
}

/// As successive writes return higher tokens, the cache must advance so that a
/// later read carries the **latest** token (not an earlier one).
#[tokio::test]
async fn cache_advances_as_write_responses_arrive() {
    let h = Harness::setup().await;

    let create_token = h.create("pk1", "item-1", 1).await.expect("create token");
    let replace_token = h.replace("pk1", "item-1", 2).await.expect("replace token");

    assert!(
        global_lsn(&replace_token) >= global_lsn(&create_token),
        "replace token global LSN ({replace_token}) should be >= create token ({create_token})"
    );

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new().build(),
        )
        .await
        .expect("read_item should succeed");

    let read = h.observer.single_item_read();
    assert_eq!(
        read.session_token.as_deref(),
        Some(replace_token.as_str()),
        "read must carry the latest cached token, after the replace advanced it"
    );
}

/// A read issued with `ReadConsistencyStrategy::Eventual` must **not** carry a
/// session token even though the cache holds one — session consistency is not
/// effective for that request.
#[tokio::test]
async fn eventual_read_omits_session_token() {
    let h = Harness::setup().await;

    h.create("pk1", "item-1", 1)
        .await
        .expect("create should populate cache");

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new()
                .with_read_consistency_strategy(ReadConsistencyStrategy::Eventual)
                .build(),
        )
        .await
        .expect("eventual read_item should succeed");

    let read = h.observer.single_item_read();
    assert_eq!(
        read.session_token, None,
        "an Eventual read must not carry a session token"
    );
}

/// A read issued with session capturing disabled must **not** carry a session
/// token: disabling session management gates both capture and resolve.
#[tokio::test]
async fn session_capturing_disabled_omits_session_token() {
    let h = Harness::setup().await;

    h.create("pk1", "item-1", 1)
        .await
        .expect("create should populate cache");

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1")),
            OperationOptionsBuilder::new()
                .with_session_capturing_disabled(true)
                .build(),
        )
        .await
        .expect("read_item with session capturing disabled should succeed");

    let read = h.observer.single_item_read();
    assert_eq!(
        read.session_token, None,
        "a read with session capturing disabled must not carry a session token"
    );
}

/// A user-supplied session token on the operation must be sent **verbatim**,
/// taking precedence over the (newer) cached token with no merge.
#[tokio::test]
async fn user_supplied_session_token_takes_precedence() {
    let h = Harness::setup().await;

    // create → T1, replace → T2 (T2 has a strictly higher LSN; it is what the
    // cache holds). We then read with an explicit T1 and expect T1 on the wire.
    let create_token = h.create("pk1", "item-1", 1).await.expect("create token");
    let replace_token = h.replace("pk1", "item-1", 2).await.expect("replace token");
    assert!(
        global_lsn(&replace_token) > global_lsn(&create_token),
        "precondition: replace must advance the LSN ({create_token} -> {replace_token})"
    );

    h.observer.clear();
    h.driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "item-1"))
                .with_session_token(create_token.clone()),
            OperationOptionsBuilder::new().build(),
        )
        .await
        .expect("read_item should succeed");

    let read = h.observer.single_item_read();
    assert_eq!(
        read.session_token.as_deref(),
        Some(create_token.as_str()),
        "user-supplied token must be sent verbatim, not the newer cached token"
    );
}

/// A read issued before any write — i.e. against an empty cache — must carry no
/// session token.
#[tokio::test]
async fn read_before_any_write_has_no_session_token() {
    let h = Harness::setup().await;

    h.observer.clear();
    // The item does not exist, so the read returns 404; we only assert on the
    // outgoing header, which must be absent because the cache is empty.
    let _ = h
        .driver
        .execute_singleton_operation(
            CosmosOperation::read_item(h.item_ref("pk1", "missing")),
            OperationOptionsBuilder::new()
                .with_max_session_retry_count(0)
                .build(),
        )
        .await;

    let read = h.observer.single_item_read();
    assert_eq!(
        read.session_token, None,
        "a read against an empty session cache must not carry a token"
    );
}

/// Query request kind, physical range header, and outgoing session token.
type QueryRequest = (&'static str, Option<String>, Option<String>);

#[derive(Debug, Default)]
struct QueryObserver(Mutex<Vec<QueryRequest>>);

impl QueryObserver {
    fn take(&self) -> Vec<QueryRequest> {
        let mut requests = std::mem::take(&mut *self.0.lock().unwrap());
        requests.sort();
        requests
    }
}

impl RequestObserver for QueryObserver {
    fn on_request(&self, request: &Request) {
        let header = |name: &'static str| {
            request
                .headers()
                .get_optional_str(&HeaderName::from_static(name))
                .map(str::to_owned)
        };
        let kind = if header("x-ms-cosmos-is-query-plan-request").is_some() {
            "plan"
        } else if header("x-ms-documentdb-isquery").is_some() {
            "data"
        } else {
            return;
        };
        self.0.lock().unwrap().push((
            kind,
            header("x-ms-documentdb-partitionkeyrangeid"),
            header("x-ms-session-token"),
        ));
    }
}

/// Classic Gateway queries send only the caller-token segment for each targeted physical range.
#[tokio::test]
async fn explicit_compound_token_is_scoped_per_classic_gateway_query_range() {
    const TOKEN: &str = "0:0#0#0=0,1:0#0#0=0";
    let observer = Arc::new(QueryObserver::default());
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        Url::parse(EMULATOR_GATEWAY_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);
    let emulator =
        Arc::new(InMemoryEmulatorHttpClient::new(config).with_request_observer(observer.clone()));
    emulator.store().create_database("db");
    emulator.store().create_container_with_config(
        "db",
        "coll",
        serde_json::from_value(serde_json::json!({"paths": ["/pk"], "kind": "Hash", "version": 2}))
            .unwrap(),
        ContainerConfig::new()
            .with_partition_count(2)
            .build()
            .unwrap(),
    );
    let client = CosmosClientBuilder::new()
        .with_runtime(
            CosmosRuntimeBuilder::from(emulator.runtime_builder())
                .build()
                .await
                .unwrap(),
        )
        .build(
            azure_data_cosmos::AccountReference::with_authentication_key(
                EMULATOR_GATEWAY_URL.parse::<AccountEndpoint>().unwrap(),
                Secret::new(EMULATOR_KEY),
            ),
            RoutingStrategy::ProximityTo(Region::EAST_US),
        )
        .await
        .unwrap();
    let container = client
        .database_client("db")
        .container_client("coll", None)
        .await
        .unwrap();
    let created = container
        .create_item(
            "red",
            "item-1",
            TestItem {
                id: "item-1".to_owned(),
                pk: "red".to_owned(),
                value: 1,
            },
            None,
        )
        .await
        .unwrap();
    let red_range = created
        .headers()
        .session_token()
        .unwrap()
        .as_str()
        .split_once(':')
        .unwrap()
        .0
        .to_owned();
    let options = |gateway_plan: bool| {
        let options = QueryOptions::default()
            .with_session_token(TOKEN)
            .with_operation_options(
                OperationOptionsBuilder::new()
                    .with_session_capturing_disabled(true)
                    .build(),
            );
        if gateway_plan {
            options.with_query_plan_mode(QueryPlanMode::GatewayOnly)
        } else {
            options
        }
    };

    for gateway_plan in [false, true] {
        observer.take();
        let _: Vec<serde_json::Value> = container
            .query_items(
                "SELECT * FROM c",
                FeedScope::full_container(),
                Some(options(gateway_plan)),
            )
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let requests = observer.take();
        // Query-plan requests stay token-free; each fan-out request carries only its range.
        let data = |id: &str| ("data", Some(id.to_owned()), Some(format!("{id}:0#0#0=0")));
        assert_eq!(
            requests,
            [data("0"), data("1")]
                .into_iter()
                .chain(gateway_plan.then_some(("plan", None, None)))
                .collect::<Vec<_>>(),
            "gateway_plan={gateway_plan}"
        );
    }

    let _: Vec<serde_json::Value> = container
        .query_items(
            "SELECT * FROM c",
            FeedScope::partition("red"),
            Some(options(false)),
        )
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let requests = observer.take();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].0, "data");
    assert_eq!(
        requests[0].2.as_deref(),
        Some(format!("{red_range}:0#0#0=0").as_str())
    );
}
