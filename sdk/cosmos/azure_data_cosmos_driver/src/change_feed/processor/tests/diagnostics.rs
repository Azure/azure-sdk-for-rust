// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

use crate::{
    change_feed::processor::{
        cancellation::RunCancellation,
        diagnostics::{
            current, ChangeFeedProcessorDiagnostics, ChangeFeedProcessorPhase as P,
            DiagnosticEvent, Phase,
        },
    },
    diagnostics::DiagnosticsContext,
    models::ActivityId,
    CosmosError, CosmosStatus,
};
use azure_core::http::StatusCode;

fn error() -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
        .with_message("AccountKey=secret; token=c2.private; body={\"private\":\"item\"}")
        .build()
}

#[test]
fn concurrent_phase_replacement_is_bounded_consistent_and_keeps_copies_independent() {
    let runs = (0..4)
        .map(|i| ChangeFeedProcessorDiagnostics::new(format!("work-{i}"), format!("worker-{i}")))
        .collect::<Vec<_>>();
    std::thread::scope(|scope| {
        for reader in &runs {
            for writer in 0..8 {
                scope.spawn(move || {
                    for i in 0..500 {
                        let phase = if i % 2 == 0 {
                            P::SourceRead
                        } else {
                            P::Checkpoint
                        };
                        let lease = format!("lease-{writer}-{i}");
                        reader
                            .failure(phase, Some(&lease), &error(), &lease, false)
                            .unwrap();
                        let snapshot = reader.snapshot().unwrap();
                        assert!(snapshot.failures().len() <= 2);
                        for failure in snapshot.failures() {
                            assert!(failure
                                .message()
                                .starts_with(failure.lease_token().unwrap()));
                            assert!(!failure.message().contains("secret"));
                        }
                    }
                });
            }
        }
    });
    for (i, reader) in runs.iter().enumerate() {
        let old = reader.snapshot().unwrap();
        assert_eq!(old.workload_name(), format!("work-{i}"));
        assert_eq!(old.failures().len(), 2);
        reader
            .failure(
                P::Checkpoint,
                Some("another-lease"),
                &error(),
                "Replacement failure.",
                false,
            )
            .unwrap();
        let new = reader.snapshot().unwrap();
        assert_eq!(old.failures()[0], new.failures()[0]);
        assert_ne!(old.failures()[1], new.failures()[1]);
        let mut success = Phase::new(
            Some(reader.clone()),
            P::Checkpoint,
            Some("another-lease".into()),
        );
        success.finish(&Ok(()), "", false);
        assert_eq!(reader.snapshot().unwrap(), new);
    }
}

#[test]
fn long_identity_and_safe_messages_are_not_truncated_and_errors_are_not_retained() {
    let name = "customer-identity\u{2603}".repeat(3000);
    let reader = ChangeFeedProcessorDiagnostics::new(name.clone(), name.clone());
    let safe = "A deliberately long sanitized explanation. ".repeat(6000);
    reader
        .failure(P::Checkpoint, Some(&name), &error(), &safe, false)
        .unwrap();
    let snapshot = reader.snapshot().unwrap();
    assert_eq!(snapshot.workload_name(), name);
    assert_eq!(snapshot.worker_name(), name);
    assert_eq!(snapshot.failures()[0].lease_token(), Some(name.as_str()));
    assert!(snapshot.failures()[0].message().starts_with(&safe));
    assert!(!snapshot.failures()[0].message().contains("c2.private"));
    let projected = serde_json::json!({
        "workload_name":snapshot.workload_name(),"worker_name":snapshot.worker_name(),
        "failures":snapshot.failures().iter().map(|failure|serde_json::json!({
            "lease_token":failure.lease_token(),"phase":failure.phase().name(),
            "observed_at":failure.observed_at().format(&time::format_description::well_known::Rfc3339).unwrap(),
            "message":failure.message(),
        })).collect::<Vec<_>>(),
    });
    assert_eq!(projected.as_object().unwrap().len(), 3);
    assert_eq!(projected["failures"][0].as_object().unwrap().len(), 4);
    let weak = std::sync::Arc::downgrade(&reader.0);
    drop(reader);
    assert!(
        weak.upgrade().is_none(),
        "owned snapshot must not retain the run store"
    );
    assert_eq!(snapshot.failures().len(), 1);
}

#[tokio::test]
async fn scoped_association_preserves_request_facts_does_not_leak_and_restores_after_panic() {
    let reader = ChangeFeedProcessorDiagnostics::new("one".into(), "worker".into());
    let (a, b) = futures::join!(
        reader.scope(async {
            tokio::task::yield_now().await;
            DiagnosticsContext::for_testing(ActivityId::new_uuid())
        }),
        async {
            tokio::task::yield_now().await;
            DiagnosticsContext::for_testing(ActivityId::new_uuid())
        }
    );
    assert!(b.change_feed_processor_diagnostics().is_none());
    let retained = a.change_feed_processor_diagnostics().unwrap();
    let json = a.to_json_string(Some(crate::options::DiagnosticsVerbosity::Detailed));
    let old = retained.snapshot().unwrap();
    reader
        .failure(
            P::SourceRead,
            Some("peer-lease"),
            &error(),
            "Read failed; the turn will replay.",
            false,
        )
        .unwrap();
    assert!(old.failures().is_empty());
    let later = retained.snapshot().unwrap();
    assert_eq!(later.failures()[0].lease_token(), Some("peer-lease"));
    assert_eq!(
        a.to_json_string(Some(crate::options::DiagnosticsVerbosity::Detailed)),
        json
    );
    assert!(!json.contains("failures"));
    use futures::FutureExt;
    let _ = std::panic::AssertUnwindSafe(reader.scope(async { panic!("test unwind") }))
        .catch_unwind()
        .await;
    assert!(current().is_none());
}

#[test]
fn unavailable_required_state_is_an_error_not_an_empty_snapshot() {
    let reader = ChangeFeedProcessorDiagnostics::new("one".into(), "worker".into());
    let copy = reader.clone();
    let _ = std::thread::spawn(move || {
        let _lock = copy.0.failures.lock().unwrap();
        panic!("poison diagnostic state");
    })
    .join();
    assert!(reader.snapshot().is_err());
    assert!(reader.driver_snapshot().is_err());
    assert!(reader
        .record_adapter_failure(P::ApplicationCallback, "lease", &error())
        .is_err());
}

#[test]
fn plain_cancellation_and_pending_phases_do_not_invent_failures() {
    let reader = ChangeFeedProcessorDiagnostics::new("one".into(), "worker".into());
    let mut observation = Phase::new(Some(reader.clone()), P::SourceRead, Some("lease".into()));
    assert!(reader.snapshot().unwrap().failures().is_empty());
    observation.finish::<()>(&Err(RunCancellation::error()), "", false);
    assert!(reader.snapshot().unwrap().failures().is_empty());
    assert!(reader
        .record_adapter_failure(P::Checkpoint, "lease", &error())
        .is_err());
}

#[test]
fn documented_synthetic_continuation_matches_its_decoded_json_without_using_real_tokens() {
    use base64::Engine;
    let spec = include_str!(
        "../../../../../docs/specs/cfp-single-worker/08-health-and-persistent-failures.md"
    );
    let encoded = spec.lines().find(|line| line.starts_with("c2.")).unwrap();
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&encoded[3..])
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    let section = spec.split("Decoding that example reveals").nth(1).unwrap();
    let json = section
        .split("```json")
        .nth(1)
        .unwrap()
        .split("```")
        .next()
        .unwrap();
    assert_eq!(
        value,
        serde_json::from_str::<serde_json::Value>(json).unwrap()
    );
}

#[test]
fn occurrence_logs_have_named_events_severity_identity_and_no_read_side_effects() {
    // Other diagnostics tests install process-wide filters; isolate callsite caches.
    if std::env::var_os("COSMOS_CFP_LOG_TEST_CHILD").is_none() {
        let output=std::process::Command::new(std::env::current_exe().unwrap())
            .args(["change_feed::processor::tests::diagnostics::occurrence_logs_have_named_events_severity_identity_and_no_read_side_effects","--exact","--nocapture"])
            .env("COSMOS_CFP_LOG_TEST_CHILD","1").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };
    use tracing::{
        field::{Field, Visit},
        Subscriber,
    };
    use tracing_subscriber::{
        layer::{Context, SubscriberExt},
        Layer,
    };
    type Log = (&'static str, tracing::Level, BTreeMap<String, String>);
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<Log>>>);
    struct Fields(BTreeMap<String, String>);
    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }
    }
    impl<S: Subscriber> Layer<S> for Sink {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push((
                event.metadata().name(),
                *event.metadata().level(),
                fields.0,
            ));
        }
    }
    let sink = Sink::default();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(sink.clone()), || {
        let reader = ChangeFeedProcessorDiagnostics::new("work\nquoted\"".into(), "worker".into());
        let mut callback = Phase::new(
            Some(reader.clone()),
            P::ApplicationCallback,
            Some("peer-lease".into()),
        );
        callback.finish::<()>(
            &Err(error()),
            "The application handler returned an error. The batch was not acknowledged.",
            false,
        );
        reader.event(
            DiagnosticEvent::RetryScheduled,
            Some(P::SourceRead),
            Some("lease"),
            "Source read will be retried in 500 ms.",
        );
        reader.event(
            DiagnosticEvent::CheckpointDecided,
            Some(P::Checkpoint),
            Some("lease"),
            "Checkpoint deferred because the interval has not elapsed.",
        );
        reader
            .failure(
                P::Checkpoint,
                Some("lease"),
                &error(),
                "Whether the write was saved is unknown. This worker stopped processing the lease.",
                false,
            )
            .unwrap();
        let old = reader.snapshot().unwrap();
        let count = sink.0.lock().unwrap().len();
        assert_eq!(reader.snapshot().unwrap(), old);
        assert_eq!(sink.0.lock().unwrap().len(), count);
        reader.report_stopped(&Err(error()));
    });
    let captured = sink.0.lock().unwrap();
    let created = captured.iter().find(|e| e.0 == "cfp.run_created").unwrap();
    assert_eq!(created.1, tracing::Level::INFO);
    assert!(!created.2.contains_key("lease_token"));
    let failure = captured
        .iter()
        .find(|e| {
            e.0 == "cfp.failure"
                && e.2.get("phase").map(String::as_str) == Some("application_callback")
        })
        .unwrap();
    assert_eq!(failure.1, tracing::Level::WARN);
    assert_eq!(failure.2["workload_name"], "work\nquoted\"");
    assert_eq!(failure.2["lease_token"], "peer-lease");
    assert!(failure.2.contains_key("observed_at"));
    assert!(failure.2["message"].contains("not acknowledged"));
    assert!(captured
        .iter()
        .any(|e| e.0 == "cfp.phase_started" && e.1 == tracing::Level::TRACE));
    assert!(captured
        .iter()
        .any(|e| e.0 == "cfp.phase_completed" && e.1 == tracing::Level::TRACE));
    assert!(captured
        .iter()
        .any(|e| e.0 == "cfp.retry_scheduled" && e.1 == tracing::Level::DEBUG));
    assert!(captured
        .iter()
        .any(|e| e.0 == "cfp.run_stopped" && e.1 == tracing::Level::ERROR));
    for event in captured.iter() {
        assert_eq!(event.2["worker_name"], "worker");
        let text = format!("{:?}", event.2);
        for secret in ["AccountKey", "c2.private", "\\\"private\\\""] {
            assert!(!text.contains(secret));
        }
        assert!(
            !event.2.contains_key("error"),
            "one useful message, not duplicate exception text"
        );
    }
}
