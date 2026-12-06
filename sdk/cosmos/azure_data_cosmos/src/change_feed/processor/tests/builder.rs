// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use super::super::{
    ChangeFeedCheckpointPolicy, ChangeFeedItem, ChangeFeedMode, ChangeFeedProcessorBuilder,
    ChangeFeedProcessorContext, ChangeFeedStartFrom, Duration, LeaseStoreOptions, MaxItemCountHint,
};
use crate::{
    options::Region, AccountReference, ContainerClient, CosmosClientBuilder, CosmosRuntimeBuilder,
    RoutingStrategy,
};
use azure_core::{
    credentials::Secret,
    http::{Request, StatusCode},
    time::OffsetDateTime,
};
use azure_data_cosmos_driver::in_memory_emulator::{
    InMemoryEmulatorHttpClient, RequestObserver, VirtualAccountConfig, VirtualRegion,
};
use std::{
    future::{ready, Ready},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

type Builder = ChangeFeedProcessorBuilder<serde_json::Value>;

static HANDLER_CALLS: AtomicUsize = AtomicUsize::new(0);

fn handler(
    _context: ChangeFeedProcessorContext,
    _changes: Vec<ChangeFeedItem<serde_json::Value>>,
) -> Ready<crate::Result<()>> {
    HANDLER_CALLS.fetch_add(1, Ordering::SeqCst);
    ready(Ok(()))
}

#[derive(Debug, Default)]
struct RequestCounter(AtomicUsize);

impl RequestObserver for RequestCounter {
    fn on_request(&self, _request: &Request) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Fixture {
    source: ContainerClient,
    leases: ContainerClient,
    requests: Arc<RequestCounter>,
}

impl Fixture {
    async fn new() -> crate::Result<Self> {
        let endpoint = "https://eastus.emulator.local";
        let config =
            VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.parse()?)])?;
        let requests = Arc::new(RequestCounter::default());
        let emulator = Arc::new(
            InMemoryEmulatorHttpClient::new(config).with_request_observer(requests.clone()),
        );
        let store = emulator.store();
        store.create_database("cfp");
        for name in ["source", "leases"] {
            store.create_container(
                "cfp",
                name,
                serde_json::from_value(serde_json::json!({
                    "paths": ["/id"],
                    "kind": "Hash",
                    "version": 2
                }))?,
            );
        }
        let runtime = CosmosRuntimeBuilder::from(emulator.runtime_builder())
            .build()
            .await?;
        let client = CosmosClientBuilder::new()
            .with_runtime(runtime)
            .build(
                AccountReference::with_authentication_key(
                    endpoint.parse()?,
                    Secret::new("dGVzdGtleQ=="),
                ),
                RoutingStrategy::ProximityTo(Region::EAST_US),
            )
            .await?;
        let database = client.database_client("cfp");
        Ok(Self {
            source: database.container_client("source", None).await?,
            leases: database.container_client("leases", None).await?,
            requests,
        })
    }

    fn builder(&self, mode: ChangeFeedMode, workload: &str, worker: &str) -> Builder {
        ChangeFeedProcessorBuilder::new(
            mode,
            self.source.clone(),
            LeaseStoreOptions::CosmosDb {
                lease_container: self.leases.clone(),
            },
            workload,
            worker,
            handler,
        )
    }

    fn latest(&self) -> Builder {
        self.builder(ChangeFeedMode::LatestVersion, "orders", "worker-01")
    }
}

fn assert_rejected(builder: Builder, status: StatusCode, message: &str) {
    let error = builder
        .build()
        .err()
        .expect("configuration must be rejected");
    assert_eq!(error.status().status_code(), status);
    assert!(
        error.to_string().contains(message),
        "expected {message:?}, got {error}"
    );
}

#[tokio::test]
async fn rejects_blank_identities_without_normalizing_valid_names() -> crate::Result<()> {
    let fixture = Fixture::new().await?;
    for (workload, worker, field) in [
        ("", "worker", "workload_name"),
        (" \t\n", "worker", "workload_name"),
        ("orders", "", "worker_name"),
        ("orders", " \t\n", "worker_name"),
    ] {
        assert_rejected(
            fixture.builder(ChangeFeedMode::LatestVersion, workload, worker),
            StatusCode::BadRequest,
            field,
        );
    }
    let processor = fixture
        .builder(ChangeFeedMode::LatestVersion, " orders ", " worker ")
        .build()?;
    assert_eq!(processor.configuration.workload_name, " orders ");
    assert_eq!(processor.configuration.worker_name, " worker ");
    Ok(())
}

#[tokio::test]
async fn validates_effective_start_after_last_setter() -> crate::Result<()> {
    let fixture = Fixture::new().await?;
    let time = OffsetDateTime::UNIX_EPOCH;
    for mode in [
        ChangeFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes,
    ] {
        let builder = || fixture.builder(mode, "orders", "worker");
        builder()
            .with_start_time(time)
            .with_start_from_beginning()
            .with_start_from_now()
            .build()?;
        for candidate in [
            builder().with_start_from_now().with_start_time(time),
            builder().with_start_from_now().with_start_from_beginning(),
            builder().with_start_time(time).with_start_from_beginning(),
        ] {
            if mode == ChangeFeedMode::AllVersionsAndDeletes {
                assert_rejected(candidate, StatusCode::BadRequest, "AllVersionsAndDeletes");
            } else {
                candidate.build()?;
            }
        }
    }
    let processor = fixture
        .latest()
        .with_start_from_beginning()
        .with_start_time(time)
        .build()?;
    assert!(matches!(
        processor.configuration.start,
        ChangeFeedStartFrom::PointInTime(value) if value == time
    ));
    let beginning = fixture
        .latest()
        .with_start_time(time)
        .with_start_from_beginning()
        .build()?;
    assert!(matches!(
        beginning.configuration.start,
        ChangeFeedStartFrom::Beginning
    ));
    Ok(())
}

#[tokio::test]
async fn validates_timeout_and_checkpoint_boundaries() -> crate::Result<()> {
    let fixture = Fixture::new().await?;
    for interval in [Duration::ZERO, Duration::MAX] {
        assert_rejected(
            fixture
                .latest()
                .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
                    max_interval: interval,
                }),
            StatusCode::BadRequest,
            "checkpoint max_interval",
        );
        assert_rejected(
            fixture.latest().with_bootstrap_timeout(interval),
            StatusCode::BadRequest,
            "bootstrap_timeout",
        );
    }
    assert_rejected(
        fixture.latest().with_feed_poll_delay(Duration::MAX),
        StatusCode::BadRequest,
        "feed_poll_delay",
    );
    for policy in [
        ChangeFeedCheckpointPolicy::Eager,
        ChangeFeedCheckpointPolicy::Deferred {
            max_interval: Duration::from_nanos(1),
        },
    ] {
        fixture
            .latest()
            .with_checkpoint_policy(policy)
            .with_feed_poll_delay(Duration::ZERO)
            .with_bootstrap_timeout(Duration::from_nanos(1))
            .build()?;
    }
    Ok(())
}

#[tokio::test]
async fn build_and_unavailable_stop_do_not_issue_requests_or_invoke_handler() -> crate::Result<()> {
    #[derive(serde::Deserialize)]
    struct Order {
        id: String,
    }

    async fn handle_orders(
        _context: ChangeFeedProcessorContext,
        changes: Vec<ChangeFeedItem<Order>>,
    ) -> crate::Result<()> {
        HANDLER_CALLS.fetch_add(1, Ordering::SeqCst);
        for change in changes {
            if let Some(order) = change.current() {
                assert!(!order.id.is_empty());
            }
        }
        Ok(())
    }

    let fixture = Fixture::new().await?;
    let before = fixture.requests.0.load(Ordering::SeqCst);
    let processor = ChangeFeedProcessorBuilder::new(
        ChangeFeedMode::LatestVersion,
        fixture.source.clone(),
        LeaseStoreOptions::CosmosDb {
            lease_container: fixture.leases.clone(),
        },
        "orders",
        "worker-01",
        handle_orders,
    )
    .build()?;
    let configuration = &processor.configuration;
    assert!(matches!(configuration.start, ChangeFeedStartFrom::Now));
    assert_eq!(
        configuration.checkpoint_policy,
        ChangeFeedCheckpointPolicy::Deferred {
            max_interval: Duration::from_secs(300),
        }
    );
    assert_eq!(
        configuration.max_item_count,
        MaxItemCountHint::Limit(std::num::NonZeroU32::new(100).unwrap())
    );
    assert_eq!(configuration.feed_poll_delay, Duration::from_secs(5));
    assert_eq!(configuration.bootstrap_timeout, Duration::from_secs(120));
    assert!(!configuration.lease_verification_enabled_on_restart);

    let configured = fixture
        .latest()
        .with_max_item_count(MaxItemCountHint::ServerDecides)
        .with_lease_verification_enabled_on_restart(true)
        .build()?;
    assert_eq!(
        configured.configuration.max_item_count,
        MaxItemCountHint::ServerDecides
    );
    assert!(
        configured
            .configuration
            .lease_verification_enabled_on_restart
    );
    assert!(!processor.is_started());
    for result in [processor.stop().await, processor.stop().await] {
        result?;
        assert!(!processor.is_started());
    }
    assert_eq!(HANDLER_CALLS.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.requests.0.load(Ordering::SeqCst), before);
    Ok(())
}

#[tokio::test]
async fn accepts_capturing_closure_and_erases_future_type() -> crate::Result<()> {
    let fixture = Fixture::new().await?;
    let captured = Arc::new(AtomicUsize::new(0));
    let counter = captured.clone();
    let processor: super::super::ChangeFeedProcessor<serde_json::Value> =
        ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.source.clone(),
            LeaseStoreOptions::CosmosDb {
                lease_container: fixture.leases.clone(),
            },
            "orders",
            "worker-closure",
            move |_context: ChangeFeedProcessorContext,
                  changes: Vec<ChangeFeedItem<serde_json::Value>>| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(changes.len(), Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .build()?;
    assert!(!processor.is_started());
    assert_eq!(captured.load(Ordering::SeqCst), 0);
    Ok(())
}
