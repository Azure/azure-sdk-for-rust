// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use crate::{
    change_feed::processor::{
        bootstrap::{
            lease_coverage, lease_range, match_ranges, sorted_cooperatively, workload_identity,
        },
        cancellation::RunCancellation,
        lease_store::{lease_id, LeaseDocument, LeaseRecordType},
    },
    models::ChangeFeedMode,
};

#[test]
fn identity_is_account_id_case_insensitive_and_escapes_component_separators() {
    let expected = "orders%5F50%25_example_db%5F%25_container";
    assert_eq!(
        workload_identity("orders_50%", "EXAMPLE", "db_%", "container"),
        expected
    );
    assert_eq!(
        workload_identity("orders_50%", "example", "db_%", "container"),
        expected
    );
    let source = workload_identity("orders", "example", "database", "container");
    for changed in [
        workload_identity("other", "example", "database", "container"),
        workload_identity("orders", "another", "database", "container"),
        workload_identity("orders", "example", "recreated", "container"),
        workload_identity("orders", "example", "database", "recreated"),
    ] {
        assert_ne!(source, changed);
    }
    assert_ne!(
        workload_identity("a_b", "c", "d", "e"),
        workload_identity("a", "b_c", "d", "e")
    );
    assert_ne!(
        workload_identity("%5F", "c", "d", "e"),
        workload_identity("_", "c", "d", "e")
    );
}

#[test]
fn persisted_ranges_reject_invalid_or_empty_intervals() {
    for (min, max) in [
        ("", ""),
        ("80", "40"),
        ("40", "40"),
        ("GG", "FF"),
        ("", "FFFF"),
    ] {
        assert!(lease_range(min, max).is_err());
    }

    let range = lease_range("c0", "ff").unwrap();
    assert_eq!(lease_id(&range), "C0-FF");
}

fn lease(min: &str, max: &str) -> LeaseDocument {
    let feed_range = lease_range(min, max).unwrap();
    LeaseDocument {
        id: lease_id(&feed_range),
        record_type: LeaseRecordType::Lease,
        workload_identity: "test".into(),
        feed_mode: ChangeFeedMode::LatestVersion,
        feed_range,
        owner: None,
        continuation_token: None,
        last_heartbeat_at: None,
        processed_at: None,
    }
}

#[tokio::test]
async fn linear_matching_counts_real_forward_only_comparisons_across_many_separated_parents() {
    let cancellation = RunCancellation::default();
    for parents in [1, 8, 64, 1024, 4096] {
        let boundary = |index: u32| {
            if index == 0 {
                String::new()
            } else {
                format!("{index:08X}")
            }
        };
        let mut discovered = Vec::new();
        let mut leases = Vec::new();
        let mut expected = Vec::new();
        for parent in 0..parents {
            let start = parent * 8;
            leases.push(lease(&boundary(start), &boundary(start + 6)));
            for child in 0..3 {
                discovered.push(
                    lease_range(
                        &boundary(start + child * 2),
                        &boundary(start + (child + 1) * 2),
                    )
                    .unwrap(),
                );
            }
            let gap_max = if parent + 1 == parents {
                "FF".into()
            } else {
                boundary(start + 8)
            };
            let gap = lease_range(&boundary(start + 6), &gap_max).unwrap();
            discovered.push(gap.clone());
            expected.push(gap);
        }
        discovered.reverse();
        leases.reverse();
        let p = discovered.len();
        let l = leases.len();
        let coverage = lease_coverage(&leases, &cancellation).await.unwrap();
        let mut comparisons = 0;
        let missing = match_ranges(discovered, &coverage, || comparisons += 1, &cancellation)
            .await
            .unwrap();
        assert_eq!(missing, expected);
        assert!(
            comparisons <= p + l,
            "{p} sources/{l} leases used {comparisons} comparisons"
        );
        eprintln!(
            "r5 linear matching: P={p}, L={l}, comparisons={comparisons}, bound={}",
            p + l
        );
    }
}

#[tokio::test]
async fn coverage_combines_only_adjacent_leases_and_rejects_all_distinct_overlaps() {
    let cancellation = RunCancellation::default();
    let adjacent = [lease("", "20"), lease("20", "40")];
    assert_eq!(
        lease_coverage(&adjacent, &cancellation).await.unwrap(),
        vec![lease_range("", "40").unwrap()]
    );
    for children in [
        vec![lease("", "20")],
        vec![lease("", "20"), lease("20", "40")],
        vec![lease("10", "30")],
    ] {
        let mut records = vec![lease("", "40")];
        records.extend(children);
        let error = lease_coverage(&records, &cancellation)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("-40"));
        assert!(error.contains(&records[1].id));
    }
}

#[tokio::test]
async fn large_coverage_sort_yields_and_discards_work_on_cancellation() {
    let cancellation = RunCancellation::default();
    let mut sorting = Box::pin(sorted_cooperatively(
        (0..100_000).rev().collect(),
        &cancellation,
    ));
    assert!(futures::poll!(sorting.as_mut()).is_pending());
    cancellation.request();
    assert!(RunCancellation::is_canceled(&sorting.await.unwrap_err()));
}
