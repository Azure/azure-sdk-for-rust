// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md

use super::{
    body, cleanup, entries,
    processing::{handle, until, Fixture, Order},
    required_env, test_error, ChangeFeedLeaseStore, ChangeFeedMode, ChangeFeedProcessorBuilder,
    Result,
};
use crate::{
    feed::ChangeFeedPageIterator,
    models::ChangeFeedItem,
    options::{ChangeFeedCheckpointPolicy, ChangeFeedStartFrom, LeaseStoreOptions},
    CosmosClient, FeedScope,
};
use azure_data_cosmos_driver::change_feed::CosmosLeaseStore;
use futures::StreamExt;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use time::OffsetDateTime;

struct PullObservation {
    items: Vec<ChangeFeedItem<Order>>,
    pages: usize,
    empty: usize,
}

async fn observe_pull(
    name: &str,
    mut reader: ChangeFeedPageIterator<ChangeFeedItem<Order>>,
    expected: &[Order],
) -> Result<PullObservation> {
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut observation = PullObservation {
        items: Vec::new(),
        pages: 0,
        empty: 0,
    };
    loop {
        let page = match tokio::time::timeout_at(deadline.into(), reader.next()).await {
            Ok(Some(result)) => result?,
            Ok(None) => return Err(test_error("control pull reader unexpectedly ended")),
            Err(_) => break,
        };
        observation.pages += 1;
        observation.empty += usize::from(page.items().is_empty());
        if observation.pages <= 2 || !page.items().is_empty() {
            eprintln!(
                "Same-source pull: reader={name}, page={}, items={}, headers={:?}, continuation={}",
                observation.pages,
                page.items().len(),
                page.headers(),
                reader.to_continuation_token()?.as_str()
            );
        }
        observation.items.extend(page.into_items());
        if expected.iter().all(|order| {
            observation
                .items
                .iter()
                .any(|item| item.current() == Some(order))
        }) {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    eprintln!(
        "Same-source pull result: reader={name}, pages={}, empty={}, received={:?}",
        observation.pages,
        observation.empty,
        observation
            .items
            .iter()
            .map(|item| (item.current(), item.metadata()))
            .collect::<Vec<_>>()
    );
    Ok(observation)
}

#[tokio::test]
#[ignore = "requires authorized real multi-write Cosmos and actual change-feed crts"]
async fn timestamp_start_same_source_pull_control_and_cfp_compare_confirmed_history() -> Result<()>
{
    if std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() != Ok("1") {
        return Err(test_error(
            "same-source timestamp diagnosis requires authorized real Cosmos",
        ));
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter("error,cosmos_cfp_timestamp=debug")
        .with_test_writer()
        .try_init();
    let fixture = Fixture::new(false, Vec::new()).await?;
    let old = fixture.order("same-source-old", 1);
    fixture
        .source
        .create_item(&old.id, &old.id, &old, None)
        .await?;
    let boundary = (OffsetDateTime::now_utc() + time::Duration::seconds(2))
        .replace_nanosecond(0)
        .unwrap();
    tokio::time::sleep(
        Duration::try_from((boundary - OffsetDateTime::now_utc()).max(time::Duration::ZERO))
            .unwrap()
            + Duration::from_secs(3),
    )
    .await;
    let new = fixture.order("same-source-new", 2);
    fixture
        .source
        .create_item(&new.id, &new.id, &new, None)
        .await?;
    let (_, source) = fixture.source.change_feed_source();
    eprintln!(
        "Same-source fixture: rid={}, boundary={boundary}, old_id={}, new_id={}",
        source.rid(),
        old.id,
        new.id
    );
    for order in [&old, &new] {
        let written: serde_json::Value = fixture
            .source
            .read_item(&order.id, &order.id, None)
            .await?
            .into_model()?;
        eprintln!(
            "Same-source written item: id={}, service_ts={}, boundary_epoch={}",
            order.id,
            written["_ts"],
            boundary.unix_timestamp()
        );
    }

    // Both readers start fresh; neither reuses a checkpoint or changes source history.
    let exact = fixture
        .source
        .query_change_feed::<Order>(
            FeedScope::full_container(),
            ChangeFeedStartFrom::PointInTime(boundary),
            None,
        )
        .await?;
    let control = fixture
        .source
        .query_change_feed::<Order>(
            FeedScope::full_container(),
            ChangeFeedStartFrom::PointInTime(boundary - time::Duration::minutes(1)),
            None,
        )
        .await?;
    let expected_history = [old.clone(), new.clone()];
    let (exact, control) = futures::join!(
        observe_pull("same-T-before-CFP", exact, std::slice::from_ref(&new)),
        observe_pull("earlier-start-control", control, &expected_history),
    );
    let exact = exact?;
    let control = control?;
    let mut failures = Vec::new();
    let boundary_epoch = u64::try_from(boundary.unix_timestamp())
        .map_err(|_| test_error("timestamp control boundary predates Unix epoch"))?;
    for order in [&old, &new] {
        match control
            .items
            .iter()
            .find(|item| item.current() == Some(order))
        {
            Some(item) => {
                let metadata = item
                    .metadata()
                    .ok_or_else(|| test_error("control item has no change-feed metadata"))?;
                let crts = metadata
                    .conflict_resolution_timestamp()
                    .ok_or_else(|| test_error("control item has no crts"))?;
                let lsn = metadata
                    .lsn()
                    .ok_or_else(|| test_error("control item has no LSN"))?;
                eprintln!("Confirmed history evidence: id={}, crts_epoch={}, lsn={lsn:?}, boundary_epoch={}",
                    order.id, crts.as_secs(), boundary.unix_timestamp());
                if (order == &new && crts.as_secs() <= boundary_epoch)
                    || (order == &old && crts.as_secs() >= boundary_epoch)
                {
                    failures.push(format!(
                        "fixture crts does not establish expected eligibility for {}",
                        order.id
                    ));
                }
            }
            None => failures.push(format!("earlier-start control did not return {}", order.id)),
        }
    }
    let exact_items: Vec<_> = exact
        .items
        .iter()
        .filter_map(|item| item.current())
        .collect();
    if exact_items != vec![&new] {
        failures.push("fresh same-T pull did not return exactly the new item".into());
    }

    let client = CosmosClient::from(fixture.source_driver.clone());
    let leases = client
        .database_client(required_env("DATABASE_NAME")?)
        .container_client("leases", None)
        .await?;
    let (lease_driver, lease_reference) = leases.change_feed_source();
    let cosmos_store: Arc<dyn ChangeFeedLeaseStore> =
        Arc::new(CosmosLeaseStore::new(lease_driver, lease_reference));
    for cosmos in [false, true] {
        let workload = if cosmos {
            format!("{}-cosmos", fixture.run)
        } else {
            fixture.run.clone()
        };
        let identity = fixture
            .namespace
            .strip_prefix(&fixture.run)
            .expect("fixture namespace starts with its workload");
        let namespace = format!("{workload}{identity}");
        let store = if cosmos {
            cosmos_store.clone()
        } else {
            fixture.store.clone()
        };
        let storage = if cosmos {
            LeaseStoreOptions::CosmosDb {
                lease_container: leases.clone(),
            }
        } else {
            LeaseStoreOptions::DriverConfigured
        };
        fixture.app.delivered.lock().unwrap().clear();
        let processor = ChangeFeedProcessorBuilder::new_with_lease_store(
            ChangeFeedMode::LatestVersion,
            fixture.source.clone(),
            storage,
            &workload,
            "worker",
            handle,
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_start_time(boundary)
        .with_feed_poll_delay(Duration::from_millis(30))
        .build()?;
        processor.start().await?;
        let result = until(|| async {
            let delivered = fixture.app.delivered.lock().unwrap().clone();
            let records = entries(store.as_ref(), &namespace).await?;
            Ok(delivered
                .iter()
                .any(|event| event.current.as_ref() == Some(&new))
                && delivered
                    .iter()
                    .all(|event| event.current.as_ref() == Some(&new))
                && delivered.iter().all(|event| {
                    records.iter().any(|entry| {
                        entry.id == event.lease
                            && body(entry)["continuation_token"].is_string()
                            && body(entry)["processed_at"].as_str().is_some_and(|value| {
                                OffsetDateTime::parse(
                                    value,
                                    &time::format_description::well_known::Rfc3339,
                                )
                                .is_ok_and(|timestamp| timestamp >= event.completed_at)
                            })
                    })
                }))
        })
        .await;
        let stopped = processor.stop().await;
        eprintln!("Same-source CFP result: cosmos_lease_store={cosmos}, result={result:?}, cleanup={stopped:?}, received={:?}",
            fixture.app.delivered.lock().unwrap().iter().map(|event| (&event.current, &event.metadata)).collect::<Vec<_>>());
        if let Err(error) = result {
            failures.push(format!("CFP cosmos={cosmos}: {error}"));
        }
        if let Err(error) = stopped {
            failures.push(format!("cleanup cosmos={cosmos}: {error}"));
        }
        cleanup(store.as_ref(), &namespace).await?;
    }
    let repeat = fixture
        .source
        .query_change_feed::<Order>(
            FeedScope::full_container(),
            ChangeFeedStartFrom::PointInTime(boundary),
            None,
        )
        .await?;
    let repeat = observe_pull("same-T-after-CFP", repeat, std::slice::from_ref(&new)).await?;
    if repeat
        .items
        .iter()
        .filter_map(|item| item.current())
        .collect::<Vec<_>>()
        != vec![&new]
    {
        failures.push("fresh same-T pull after CFP did not return exactly the new item".into());
    }
    fixture.cleanup().await?;
    if !failures.is_empty() {
        return Err(test_error(&failures.join("; ")));
    }
    Ok(())
}
