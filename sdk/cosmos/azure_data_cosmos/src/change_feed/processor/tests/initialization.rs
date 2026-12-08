// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use super::{
    assert_leases, body, cleanup, context, drive_until, entries, json, options, provider_races,
    BarrierStore, ChangeFeedMode, Duration, NonZeroUsize, Ordering, Result, Setup, StatusCode,
};

mod classified_failures;
mod provider_and_coverage;
#[cfg(feature = "fault_injection")]
mod scale_and_faults;

#[tokio::test]
async fn shared_hashmap_and_cosmos_recover_partial_initialization_with_fresh_provider() -> Result<()>
{
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let ns = ctx.namespace();
        provider_races(store.as_ref(), ns).await?;
        let (barrier, _never_release) =
            provider_and_coverage::ObservedStore::new(store.clone(), &["80-C0", "C0-FF"]);
        let opts = options("A");
        let mut first = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(4).unwrap()));
        drive_until(first.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 2
                && barrier.confirmed_lease_creates.load(Ordering::SeqCst) == 2
        })
        .await?;
        assert_eq!(barrier.entered.load(Ordering::SeqCst), 2);
        assert_eq!(barrier.confirmed_lease_creates.load(Ordering::SeqCst), 2);
        drop(first);
        drop(barrier);
        let retained = entries(store.as_ref(), ns).await?;
        assert_eq!(
            retained
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["-40", ".lock", "40-80"]
        );
        let fresh = setup.provider().await?;
        let mut contender = options("B");
        contender.bootstrap_timeout = Duration::from_secs(1);
        let mut waiting =
            Box::pin(ctx.run(fresh.as_ref(), &contender, NonZeroUsize::new(1).unwrap()));
        drive_until(waiting.as_mut(), || ctx.is_waiting_for_claim()).await?;
        ctx.advance(Duration::from_secs(1));
        assert_eq!(
            waiting.await.unwrap_err().status().status_code(),
            StatusCode::RequestTimeout
        );
        assert_eq!(entries(store.as_ref(), ns).await?, retained);
        ctx.advance(Duration::from_secs(600));
        ctx.run(fresh.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
            .await?;
        let records = entries(fresh.as_ref(), ns).await?;
        assert_leases(&records, ns);
        for previous in retained.iter().filter(|entry| !entry.id.starts_with('.')) {
            assert_eq!(
                records.iter().find(|entry| entry.id == previous.id),
                Some(previous)
            );
        }
        setup.assert_no_feed_polls();
        cleanup(fresh.as_ref(), ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_fail_closed_for_incompatible_records_and_missing_completed_coverage(
) -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let ns = ctx.namespace();
        ctx.run(store.as_ref(), &options("A"), NonZeroUsize::new(2).unwrap())
            .await?;
        let before = entries(store.as_ref(), ns).await?;
        let mut mismatch = options("B");
        mismatch.feed_mode = ChangeFeedMode::AllVersionsAndDeletes.to_driver();
        assert!(ctx
            .run(store.as_ref(), &mismatch, NonZeroUsize::new(1).unwrap())
            .await
            .is_err());
        assert_eq!(entries(store.as_ref(), ns).await?, before);
        let missing = store.read(ns, "-40").await?.unwrap();
        store.delete(ns, &missing.id, &missing.version).await?;
        let mut verify = options("B");
        verify.verify_lease_coverage = true;
        assert!(ctx
            .run(store.as_ref(), &verify, NonZeroUsize::new(1).unwrap())
            .await
            .is_err());
        assert!(store.read(ns, &missing.id).await?.is_none());
        for field in ["record_type", "workload_identity", "feed_mode"] {
            cleanup(store.as_ref(), ns).await?;
            let mut value = body(&missing);
            value[field] = match field {
                "record_type" => json!("unknown"),
                "workload_identity" => json!("another-source"),
                _ => json!("AllVersionsAndDeletes"),
            };
            store
                .create(ns, &missing.id, serde_json::to_vec(&value)?)
                .await?;
            let before = store.read(ns, &missing.id).await?.unwrap();
            assert!(ctx
                .run(store.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
                .await
                .is_err());
            assert!(store.read(ns, ".info").await?.is_none());
            assert_eq!(store.read(ns, &missing.id).await?, Some(before));
        }
        cleanup(store.as_ref(), ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_preserve_replacement_claim_and_stop_new_creates() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let ns = ctx.namespace();
        let (barrier, release) = BarrierStore::new(store.clone(), "40-80");
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        let lock = store.read(ns, ".lock").await?.unwrap();
        let mut replacement = body(&lock);
        replacement["worker_name"] = json!("replacement");
        store
            .replace(
                ns,
                ".lock",
                &lock.version,
                serde_json::to_vec(&replacement)?,
            )
            .await?;
        let replacement = store.read(ns, ".lock").await?.unwrap();
        release.send(()).unwrap();
        assert!(attempt.await.is_err());
        assert_eq!(store.read(ns, ".lock").await?, Some(replacement));
        assert!(store.read(ns, "80-C0").await?.is_none());
        assert!(store.read(ns, ".info").await?.is_none());
        cleanup(store.as_ref(), ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn source_discovery_failure_and_store_failure_do_not_publish_completion() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        ctx.fail_discovery(true);
        assert!(ctx
            .run(store.as_ref(), &options("A"), NonZeroUsize::new(1).unwrap())
            .await
            .is_err());
        assert!(entries(store.as_ref(), ctx.namespace()).await?.is_empty());
        ctx.fail_discovery(false);
        let (mut failed, _) = BarrierStore::new(store.clone(), "never");
        failed.fail_id = Some("80-C0".into());
        let error = ctx
            .run(&failed, &options("A"), NonZeroUsize::new(1).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.status().status_code(), StatusCode::ServiceUnavailable);
        assert!(store.read(ctx.namespace(), ".info").await?.is_none());
        assert!(store.read(ctx.namespace(), ".lock").await?.is_none());
        ctx.run(store.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
            .await?;
        assert_leases(
            &entries(store.as_ref(), ctx.namespace()).await?,
            ctx.namespace(),
        );
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_stop_after_claim_expiry_and_account_for_issued_write() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let (barrier, release) = BarrierStore::new(store.clone(), "40-80");
        let mut opts = options("A");
        opts.bootstrap_timeout = Duration::from_secs(1000);
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(barrier.entered.load(Ordering::SeqCst), 1);
        ctx.advance(Duration::from_secs(601));
        release.send(()).unwrap();
        assert!(attempt.await.is_err());
        let records = entries(store.as_ref(), ctx.namespace()).await?;
        assert_eq!(
            records
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["-40", "40-80"]
        );
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_recover_after_all_leases_but_before_completion_publication() -> Result<()>
{
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let (barrier, _never_release) = BarrierStore::new(store.clone(), ".info");
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(barrier.entered.load(Ordering::SeqCst), 1);
        drop(attempt);
        let before = entries(store.as_ref(), ctx.namespace()).await?;
        assert_eq!(before.len(), 5);
        assert!(!before.iter().any(|entry| entry.id == ".info"));
        ctx.advance(Duration::from_secs(601));
        let fresh = setup.provider().await?;
        ctx.run(fresh.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
            .await?;
        let after = entries(fresh.as_ref(), ctx.namespace()).await?;
        assert_leases(&after, ctx.namespace());
        for lease in before.iter().filter(|entry| !entry.id.starts_with('.')) {
            assert_eq!(after.iter().find(|entry| entry.id == lease.id), Some(lease));
        }
        cleanup(fresh.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_bound_cleanup_and_report_primary_and_cleanup_errors() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let (mut delayed, _release) = BarrierStore::new(store.clone(), "never");
        delayed.hold_release = true;
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&delayed, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            delayed.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(delayed.entered.load(Ordering::SeqCst), 1);
        assert!(store.read(ctx.namespace(), ".info").await?.is_some());
        ctx.advance(Duration::from_secs(30));
        assert_eq!(
            attempt.await.unwrap_err().status().status_code(),
            StatusCode::RequestTimeout
        );
        assert!(store.read(ctx.namespace(), ".lock").await?.is_some());
        cleanup(store.as_ref(), ctx.namespace()).await?;
        let (mut failed, _) = BarrierStore::new(store.clone(), "never");
        failed.fail_id = Some("80-C0".into());
        failed.fail_release = true;
        let error = ctx
            .run(&failed, &options("B"), NonZeroUsize::new(1).unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected storage failure"));
        assert!(error.to_string().contains("injected claim release failure"));
        assert!(store.read(ctx.namespace(), ".info").await?.is_none());
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}
