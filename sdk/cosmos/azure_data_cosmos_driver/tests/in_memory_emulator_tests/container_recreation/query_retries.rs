// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use std::{
    error::Error,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use azure_core::http::StatusCode;
use azure_data_cosmos_driver::{
    diagnostics::ExecutionContext,
    error::{
        status_codes::{self, substatus},
        CosmosError,
    },
    fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionErrorType as Fault,
        FaultInjectionResultBuilder, FaultInjectionRule, FaultInjectionRuleBuilder,
        FaultOperationType,
    },
    in_memory_emulator::WriteMode,
    options::{
        AvailabilityStrategy, ExcludedRegions, OperationOptions, OperationOptionsBuilder, Region,
        ThrottlingRetryOptionsBuilder,
    },
};

use super::{query_fault, recreate_and_seed, seed_in_partition, HedgedQuery, GATEWAY_URL, ITEM_ID};

fn west_failure(fault: Fault) -> Arc<FaultInjectionRule> {
    regional_query_rule(
        Region::WEST_US,
        FaultInjectionRuleBuilder::new(
            "west-query-fault",
            FaultInjectionResultBuilder::new().with_error(fault).build(),
        ),
    )
}

fn regional_query_rule(region: Region, rule: FaultInjectionRuleBuilder) -> Arc<FaultInjectionRule> {
    Arc::new(
        rule.with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::QueryItem)
                .with_region(region)
                .build(),
        )
        .build(),
    )
}

fn retry_options(failovers: u32, local_retries: u32) -> OperationOptions {
    OperationOptionsBuilder::new()
        .with_max_failover_retry_count(failovers)
        .with_max_session_retry_count(1)
        .with_throttling_retry_options(
            ThrottlingRetryOptionsBuilder::new()
                .with_max_retry_count(local_retries)
                .build(),
        )
        .build()
}

#[tokio::test(start_paused = true)]
async fn transient_alternate_preserves_primary_retry_with_and_session_retries() {
    for primary in [Fault::RetryWith, Fault::ReadSessionNotAvailable] {
        let other_retry = if primary == Fault::RetryWith {
            Fault::ReadSessionNotAvailable
        } else {
            Fault::RetryWith
        };
        for alternate in [
            Fault::ServiceUnavailable,
            Fault::ConnectionError,
            Fault::TooManyRequests,
            other_retry,
        ] {
            for (hedge, budget) in [(false, 1), (true, 0), (true, 1), (true, 2)] {
                let west = west_failure(alternate);
                let east = FaultInjectionRuleBuilder::new(
                    "east-once",
                    FaultInjectionResultBuilder::new()
                        .with_error(primary)
                        .build(),
                )
                .with_hit_limit(1);
                let fixture =
                    HedgedQuery::with_query_fault(east, Some(Region::EAST_US), vec![west.clone()])
                        .await;
                let token =
                    seed_in_partition(&fixture.emulator, GATEWAY_URL, "old", "seed-0").await;
                let mut options = retry_options(budget, 0);
                if !hedge {
                    options.availability_strategy = Some(AvailabilityStrategy::Disabled);
                }
                let mut plan = fixture
                    .plan(
                        fixture.query().with_session_token(token.clone()),
                        &options,
                        None,
                    )
                    .await;
                fixture.fault.arm();
                let start = tokio::time::Instant::now();
                let page = fixture
                    .driver
                    .execute_plan(&mut plan, None, options)
                    .await
                    .unwrap_or_else(|e| {
                        panic!(
                            "{primary:?} with {alternate:?}, hedge={hedge}, budget={budget}: {e}"
                        )
                    })
                    .expect("the primary retry should return a page");
                let diag = page.diagnostics();
                let docs = super::page_document_values(page);
                assert_eq!(docs.len(), 1);
                assert_eq!(docs[0]["id"], "old");
                assert_eq!(diag.hedging_started(), hedge);
                assert_eq!(west.hit_count() > 0, hedge);
                assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 0);
                // Injected failures stop before the emulator; only the successful retry reaches it.
                assert_eq!(
                    *fixture.fault.query_sessions.lock().unwrap(),
                    [Some(token.as_str().to_owned())]
                );
                let attempts = diag.requests();
                if hedge {
                    assert_eq!(attempts[1].region(), Some(&Region::WEST_US));
                    assert_eq!(attempts[1].execution_context(), ExecutionContext::Hedging);
                }
                let retry = attempts.last().unwrap();
                assert_eq!(retry.region(), Some(&Region::EAST_US));
                assert_eq!(retry.execution_context(), ExecutionContext::OperationRetry);
                assert!(retry.status().is_success());
                assert_eq!(
                    attempts
                        .iter()
                        .filter(|r| r.execution_context() == ExecutionContext::OperationRetry)
                        .count(),
                    1
                );
                assert!(!attempts
                    .iter()
                    .any(|r| r.execution_context() == ExecutionContext::RegionFailover));
                if primary == Fault::RetryWith {
                    assert!(attempts[0].status().is_retry_with());
                    assert!(start.elapsed() >= Duration::from_millis(10));
                } else {
                    assert_eq!(
                        attempts[0].status(),
                        &status_codes::READ_SESSION_NOT_AVAILABLE
                    );
                    if alternate == Fault::RetryWith {
                        assert!(
                            start.elapsed() < Duration::from_millis(10),
                            "a session retry must not inherit the alternate's 449 delay"
                        );
                    }
                }
            }
        }
    }
}

const THROTTLE_BODY: &[u8] = br#"{"code":"TooManyRequests","message":"primary throttle"}"#;

fn primary_throttle() -> FaultInjectionRuleBuilder {
    query_fault(
        CustomResponseBuilder::new(StatusCode::TooManyRequests)
            .with_header("x-ms-activity-id", "primary-activity")
            .with_header("x-ms-retry-after-ms", "37")
            .with_body(THROTTLE_BODY),
    )
}

#[tokio::test(start_paused = true)]
async fn mixed_throttle_preserves_wire_response_unless_an_outage_allows_failover() {
    for fault in [
        Fault::ServiceUnavailable,
        Fault::ConnectionError,
        Fault::RetryWith,
        Fault::ReadSessionNotAvailable,
    ] {
        for (hedge, budget, local) in [(false, 1, 0), (true, 0, 0), (true, 1, 1), (true, 3, 0)] {
            let west = west_failure(fault);
            let fixture = HedgedQuery::with_routing(
                primary_throttle(),
                Some(Region::EAST_US),
                vec![west.clone()],
                WriteMode::Single,
                &[Region::CENTRAL_US],
            )
            .await;
            let mut options = retry_options(budget, local);
            if !hedge {
                options.availability_strategy = Some(AvailabilityStrategy::Disabled);
            }
            // A different retry hint is not an outage, even if a third region is available.
            if budget == 3 && matches!(fault, Fault::ServiceUnavailable | Fault::ConnectionError) {
                options.excluded_regions =
                    Some(ExcludedRegions::new().with_region(Region::CENTRAL_US));
            }
            let mut plan = fixture.plan(fixture.query(), &options, None).await;
            fixture.fault.arm();
            let error = fixture
                .driver
                .execute_plan(&mut plan, None, options)
                .await
                .unwrap_err();
            assert!(
                error.is_from_wire(),
                "expected primary 429 with {fault:?}, budget={budget}, got {error}"
            );
            assert_eq!(error.status().status_code(), StatusCode::TooManyRequests);
            let response = error.response().unwrap();
            assert_eq!(response.headers().retry_after_ms, Some(37));
            assert_eq!(
                response.headers().activity_id.as_ref().unwrap().as_str(),
                "primary-activity"
            );
            assert_eq!(
                response.body().clone().single().unwrap().as_ref(),
                THROTTLE_BODY
            );
            let diag = error.diagnostics().unwrap();
            assert_eq!(diag.status(), Some(&error.status()));
            assert_eq!(diag.hedging_started(), hedge);
            assert_eq!(west.hit_count() > 0, hedge);
            assert_eq!(fixture.fault.rule.hit_count(), 1 + local);
            assert_eq!(
                diag.request_count(),
                (1 + local + west.hit_count()) as usize
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn service_timeout_or_server_error_on_alternate_preserves_primary_policy() {
    for alternate in [408_u16, 500, 502, 504] {
        for primary in [
            Fault::RetryWith,
            Fault::ReadSessionNotAvailable,
            Fault::TooManyRequests,
        ] {
            let west = regional_query_rule(
                Region::WEST_US,
                query_fault(CustomResponseBuilder::new(StatusCode::from(alternate))),
            );
            let east = if primary == Fault::TooManyRequests {
                primary_throttle()
            } else {
                FaultInjectionRuleBuilder::new(
                    "east-once",
                    FaultInjectionResultBuilder::new()
                        .with_error(primary)
                        .build(),
                )
            };
            let fixture = HedgedQuery::with_query_fault(
                east.with_hit_limit(1),
                Some(Region::EAST_US),
                vec![west.clone()],
            )
            .await;
            let options = retry_options(1, 0);
            let mut plan = fixture.plan(fixture.query(), &options, None).await;
            fixture.fault.arm();
            let start = tokio::time::Instant::now();
            let result = fixture.driver.execute_plan(&mut plan, None, options).await;
            assert_eq!(west.hit_count(), 1);
            let diag = if primary == Fault::TooManyRequests {
                let error = result.unwrap_err();
                assert_eq!(error.status().status_code(), StatusCode::TooManyRequests);
                assert_eq!(error.response().unwrap().headers().retry_after_ms, Some(37));
                let diag = error.diagnostics().unwrap();
                assert_eq!(diag.request_count(), 2);
                diag
            } else {
                let page = result
                    .unwrap_or_else(|err| panic!("{primary:?} with alternate {alternate}: {err}"))
                    .expect("expected the primary retry to return a page");
                let diag = page.diagnostics();
                assert_eq!(diag.request_count(), 3);
                let attempts = diag.requests();
                assert_eq!(
                    attempts[2].execution_context(),
                    ExecutionContext::OperationRetry
                );
                assert_eq!(attempts[2].region(), Some(&Region::EAST_US));
                assert!(attempts[2].status().is_success());
                if primary == Fault::RetryWith {
                    assert!(start.elapsed() >= Duration::from_millis(10));
                } else {
                    assert_eq!(
                        attempts[0].status(),
                        &status_codes::READ_SESSION_NOT_AVAILABLE
                    );
                }
                diag
            };
            let attempts = diag.requests();
            assert_eq!(attempts[1].execution_context(), ExecutionContext::Hedging);
            assert_eq!(
                attempts[1].status().status_code(),
                StatusCode::from(alternate)
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mixed_throttle_and_dual_outage_can_both_reach_a_third_region() {
    for primary in [
        primary_throttle(),
        query_fault(CustomResponseBuilder::new(StatusCode::ServiceUnavailable)),
    ] {
        let fixture = HedgedQuery::with_routing(
            primary,
            Some(Region::EAST_US),
            vec![west_failure(Fault::ServiceUnavailable)],
            WriteMode::Single,
            &[Region::CENTRAL_US],
        )
        .await;
        let options = retry_options(2, 0);
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let page = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.serving_region(), Some(Region::CENTRAL_US));
        let diag = page.diagnostics();
        assert_eq!(diag.request_count(), 3);
        assert!(diag.hedging_started());
        assert_eq!(
            diag.requests()[2].execution_context(),
            ExecutionContext::RegionFailover
        );
    }
}

fn central_outage() -> Arc<FaultInjectionRule> {
    regional_query_rule(
        Region::CENTRAL_US,
        query_fault(
            CustomResponseBuilder::new(StatusCode::ServiceUnavailable)
                .with_header("x-ms-activity-id", "central-outage"),
        ),
    )
}

#[tokio::test(start_paused = true)]
async fn mixed_throttle_does_not_restart_after_third_region_outage() {
    for (options, east_attempts) in [
        (retry_options(3, 0), 1),
        (retry_options(3, 1), 2),
        (retry_options(10, 1), 2),
        (OperationOptions::default(), 19),
    ] {
        let central = central_outage();
        let west = west_failure(Fault::ServiceUnavailable);
        let fixture = HedgedQuery::with_routing(
            primary_throttle(),
            Some(Region::EAST_US),
            vec![west.clone(), central.clone()],
            WriteMode::Single,
            &[Region::CENTRAL_US],
        )
        .await;
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let error = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap_err();
        assert_eq!(fixture.fault.rule.hit_count(), east_attempts);
        assert_eq!(west.hit_count(), 1);
        assert_eq!(central.hit_count(), 1);
        assert!(error.is_from_wire());
        assert_eq!(error.status().status_code(), StatusCode::ServiceUnavailable);
        assert_eq!(
            error
                .response()
                .unwrap()
                .headers()
                .activity_id
                .as_ref()
                .unwrap()
                .as_str(),
            "central-outage"
        );
        let diag = error.diagnostics().unwrap();
        assert_eq!(diag.status(), Some(&error.status()));
        assert_eq!(diag.request_count(), east_attempts as usize + 2);
        let attempts = diag.requests();
        let last = attempts.last().unwrap();
        assert_eq!(last.region(), Some(&Region::CENTRAL_US));
        assert_eq!(last.execution_context(), ExecutionContext::RegionFailover);
    }
}

#[tokio::test(start_paused = true)]
async fn mixed_throttle_can_reach_a_fourth_region_after_third_region_outage() {
    let fixture = HedgedQuery::with_routing(
        primary_throttle(),
        Some(Region::EAST_US),
        vec![west_failure(Fault::ServiceUnavailable), central_outage()],
        WriteMode::Single,
        &[Region::CENTRAL_US, Region::EAST_US_2],
    )
    .await;
    let options = retry_options(3, 0);
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    let page = fixture
        .driver
        .execute_plan(&mut plan, None, options)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.serving_region(), Some(Region::EAST_US_2));
    assert_eq!(
        page.diagnostics()
            .requests()
            .iter()
            .map(|attempt| attempt.region().cloned())
            .collect::<Vec<_>>(),
        [
            Region::EAST_US,
            Region::WEST_US,
            Region::CENTRAL_US,
            Region::EAST_US_2
        ]
        .map(Some)
    );
}

#[tokio::test]
async fn mixed_throttle_does_not_mask_a_later_definitive_error() {
    let central = regional_query_rule(
        Region::CENTRAL_US,
        query_fault(CustomResponseBuilder::new(StatusCode::Conflict)),
    );
    let fixture = HedgedQuery::with_routing(
        primary_throttle(),
        Some(Region::EAST_US),
        vec![west_failure(Fault::ServiceUnavailable), central.clone()],
        WriteMode::Single,
        &[Region::CENTRAL_US],
    )
    .await;
    let options = retry_options(2, 0);
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    let error = fixture
        .driver
        .execute_plan(&mut plan, None, options)
        .await
        .unwrap_err();
    assert_eq!(central.hit_count(), 1);
    assert_eq!(error.status().status_code(), StatusCode::Conflict);
    assert!(error.is_from_wire());
    assert_eq!(error.diagnostics().unwrap().status(), Some(&error.status()));
}

#[tokio::test]
async fn dual_outage_still_requires_two_failover_slots() {
    let fixture = HedgedQuery::with_query_fault(
        query_fault(CustomResponseBuilder::new(StatusCode::ServiceUnavailable)),
        None,
        Vec::new(),
    )
    .await;
    let options = retry_options(1, 0);
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    let error = fixture
        .driver
        .execute_plan(&mut plan, None, options)
        .await
        .unwrap_err();
    assert_eq!(error.status(), status_codes::TRANSPORT_GENERATED_503);
    assert_eq!(error.diagnostics().unwrap().request_count(), 2);
}

#[tokio::test]
async fn mixed_session_retry_on_multi_write_does_not_require_a_hub_latch() {
    for hedge in [false, true] {
        let east = FaultInjectionRuleBuilder::new(
            "east-lag",
            super::stale_response(StatusCode::NotFound, substatus::READ_SESSION_NOT_AVAILABLE),
        )
        .with_hit_limit(1);
        let west = Arc::new(
            query_fault(CustomResponseBuilder::new(StatusCode::ServiceUnavailable))
                .with_condition(
                    FaultInjectionConditionBuilder::new()
                        .with_operation_type(FaultOperationType::QueryItem)
                        .with_region(Region::WEST_US)
                        .build(),
                )
                .with_hit_limit(1)
                .build(),
        );
        let fixture = HedgedQuery::with_routing(
            east,
            Some(Region::EAST_US),
            if hedge { vec![west] } else { Vec::new() },
            WriteMode::Multi,
            &[Region::CENTRAL_US],
        )
        .await;
        let mut options = retry_options(1, 0);
        if !hedge {
            options.availability_strategy = Some(AvailabilityStrategy::Disabled);
        }
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let page = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap()
            .unwrap();
        let diag = page.diagnostics();
        assert_eq!(diag.request_count(), 2 + usize::from(hedge));
        assert_eq!(diag.hedging_started(), hedge);
        let attempts = diag.requests();
        assert_eq!(
            attempts[0].status(),
            &status_codes::READ_SESSION_NOT_AVAILABLE
        );
        if hedge {
            assert_eq!(
                attempts[1].status().status_code(),
                StatusCode::ServiceUnavailable
            );
        }
        let retry = attempts.last().unwrap();
        assert_eq!(retry.execution_context(), ExecutionContext::OperationRetry);
        assert_eq!(retry.region(), Some(&Region::WEST_US));
        assert!(retry.status().is_success());
    }
}

#[tokio::test(start_paused = true)]
async fn session_exhaustion_respects_shared_refresh_deadline_after_matching_or_mixed_race() {
    for mixed in [false, true] {
        let metadata = super::delayed_container_get(Duration::from_secs(4));
        let mut rules = vec![metadata.clone()];
        if mixed {
            rules.push(west_failure(Fault::ServiceUnavailable));
        }
        let fixture = HedgedQuery::with_rules(
            StatusCode::NotFound,
            substatus::READ_SESSION_NOT_AVAILABLE,
            mixed.then_some(Region::EAST_US),
            rules,
        )
        .await;
        let diag =
            super::assert_shared_refresh_timeout(&fixture, &metadata, retry_options(1, 0), 3).await;
        let attempts = diag.requests();
        assert_eq!(
            attempts[0].status(),
            &status_codes::READ_SESSION_NOT_AVAILABLE
        );
        assert_eq!(
            attempts[1].status().status_code(),
            if mixed {
                StatusCode::ServiceUnavailable
            } else {
                StatusCode::NotFound
            }
        );
        assert_eq!(
            attempts[2].execution_context(),
            ExecutionContext::OperationRetry
        );
        assert_eq!(
            attempts[2].status(),
            &status_codes::READ_SESSION_NOT_AVAILABLE
        );
        assert_eq!(fixture.fault.rule.hit_count(), if mixed { 2 } else { 3 });
    }
}

#[tokio::test(start_paused = true)]
async fn alternate_finishing_first_does_not_change_the_primary_retry_policy() {
    for primary in [
        Fault::RetryWith,
        Fault::ReadSessionNotAvailable,
        Fault::TooManyRequests,
    ] {
        for alternate in [
            Fault::ServiceUnavailable,
            Fault::TooManyRequests,
            Fault::ReadSessionNotAvailable,
            Fault::RetryWith,
        ] {
            if primary == alternate {
                continue;
            }
            let rule = FaultInjectionRuleBuilder::new(
                "delayed-primary",
                FaultInjectionResultBuilder::new()
                    .with_delay(Duration::from_secs(2))
                    .with_error(primary)
                    .build(),
            )
            .with_hit_limit(1);
            let west = west_failure(alternate);
            let fixture =
                HedgedQuery::with_query_fault(rule, Some(Region::EAST_US), vec![west.clone()])
                    .await;
            let options = retry_options(1, 0);
            let mut plan = fixture.plan(fixture.query(), &options, None).await;
            fixture.fault.arm();
            let request = fixture.driver.execute_plan(&mut plan, None, options);
            tokio::pin!(request);
            assert!(
                tokio::time::timeout(Duration::from_millis(1500), &mut request)
                    .await
                    .is_err()
            );
            assert_eq!(
                west.hit_count(),
                1,
                "the alternate must have failed before the primary"
            );
            let result = request.await;
            if primary == Fault::TooManyRequests {
                let error = result.unwrap_err();
                assert!(error.is_from_wire());
                assert!(error.status().is_throttled());
            } else {
                let page = result.unwrap().unwrap();
                assert_eq!(page.serving_region(), Some(Region::EAST_US));
                assert_eq!(
                    page.diagnostics().requests()[2].execution_context(),
                    ExecutionContext::OperationRetry
                );
            }
        }
    }
}

#[tokio::test]
async fn healthy_alternate_serves_the_page_after_a_primary_outage() {
    for fault in [Fault::ServiceUnavailable, Fault::ConnectionError] {
        let east = FaultInjectionRuleBuilder::new(
            "east-unavailable",
            FaultInjectionResultBuilder::new().with_error(fault).build(),
        );
        let fixture = HedgedQuery::with_query_fault(east, Some(Region::EAST_US), Vec::new()).await;
        seed_in_partition(&fixture.emulator, GATEWAY_URL, "original", "seed-0").await;
        let options = retry_options(1, 0);
        let plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let pages = fixture
            .assert_seeded_pages(plan, &options, "original")
            .await;
        assert_eq!(
            pages[0].requests().last().unwrap().region(),
            Some(&Region::WEST_US)
        );
        assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn mixed_session_exhaustion_keeps_wire_source_and_does_not_restart_explicit_session() {
    let fixture = HedgedQuery::with_rules(
        StatusCode::NotFound,
        substatus::READ_SESSION_NOT_AVAILABLE,
        Some(Region::EAST_US),
        vec![west_failure(Fault::ServiceUnavailable)],
    )
    .await;
    let token = seed_in_partition(&fixture.emulator, GATEWAY_URL, "old", "seed-0").await;
    let mut options = retry_options(2, 0);
    options.max_session_retry_count = Some(0);
    let mut plan = fixture
        .plan(fixture.query().with_session_token(token), &options, None)
        .await;
    fixture.fault.arm();
    let error = fixture
        .driver
        .execute_plan(&mut plan, None, options)
        .await
        .unwrap_err();
    assert_eq!(
        error.status(),
        status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE
    );
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<CosmosError>()
        .unwrap();
    assert_eq!(source.status(), status_codes::READ_SESSION_NOT_AVAILABLE);
    assert!(source.is_from_wire());
    assert_eq!(error.diagnostics().unwrap().request_count(), 2);
    assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stale_name_from_either_region_checks_unchanged_container_once() {
    for (stale, other) in [
        (Region::EAST_US, Region::WEST_US),
        (Region::WEST_US, Region::EAST_US),
    ] {
        let outage = Arc::new(
            query_fault(CustomResponseBuilder::new(StatusCode::ServiceUnavailable))
                .with_condition(
                    FaultInjectionConditionBuilder::new()
                        .with_operation_type(FaultOperationType::QueryItem)
                        .with_region(other)
                        .build(),
                )
                .build(),
        );
        let fixture = HedgedQuery::with_rules(
            StatusCode::Gone,
            substatus::NAME_CACHE_STALE,
            Some(stale),
            vec![outage.clone()],
        )
        .await;
        let options = OperationOptions::default();
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let error = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap_err();
        assert_eq!(error.status(), status_codes::NAME_CACHE_STALE);
        assert_eq!(error.diagnostics().unwrap().status(), Some(&error.status()));
        assert_eq!(fixture.fault.rule.hit_count(), 1);
        assert_eq!(outage.hit_count(), 1);
        assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.fault.requests.document_query_count(), 0);
    }
}

#[tokio::test]
async fn stale_name_is_recovered_before_an_unrelated_failover_can_hide_it() {
    let stale = Arc::new(
        FaultInjectionRuleBuilder::new(
            "two-stale",
            super::stale_response(StatusCode::Gone, substatus::NAME_CACHE_STALE),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::QueryItem)
                .build(),
        )
        .with_hit_limit(2)
        .build(),
    );
    stale.disable();
    let fallback =
        query_fault(CustomResponseBuilder::new(StatusCode::ServiceUnavailable)).with_hit_limit(1);
    let fixture = HedgedQuery::with_query_fault(fallback, None, vec![stale.clone()]).await;
    let options = retry_options(2, 0);
    let plan = fixture.plan(fixture.query(), &options, None).await;
    recreate_and_seed(&fixture.emulator).await;
    fixture.fault.arm();
    stale.enable();
    let pages = fixture.assert_seeded_pages(plan, &options, ITEM_ID).await;
    assert!(pages[0].hedging_started());
    assert_eq!(stale.hit_count(), 2);
    assert_eq!(fixture.fault.rule.hit_count(), 0);
    assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 1);
}
