// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::TestResult;
use azure_core::http::headers::HeaderName;
use azure_data_cosmos_driver::{
    models::OperationType,
    options::Region,
    transport_observer::{HttpExchange, HttpOutcome, HttpOutcomeKind, TransportObserver},
};
use serde_json::Value;
use std::sync::Mutex;

#[derive(Debug)]
struct ServedQuery {
    range: String,
    region: String,
    body: Value,
    continuation: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct QueryWire(Mutex<Vec<ServedQuery>>);

impl TransportObserver for QueryWire {
    fn on_start(&self, _: &HttpExchange) {}

    fn on_complete(&self, exchange: &HttpExchange, outcome: &HttpOutcome) {
        if exchange.operation_type() != Some(OperationType::Query)
            || !matches!(
                outcome.kind(),
                HttpOutcomeKind::Response { status: 200, .. }
            )
        {
            return;
        }
        let (Some(headers), Some(region), Some(body)) =
            (exchange.headers(), exchange.region(), exchange.body())
        else {
            return;
        };
        let Some(range) = headers.get_optional_str(&HeaderName::from_static(
            "x-ms-documentdb-partitionkeyrangeid",
        )) else {
            return;
        };
        self.0.lock().unwrap().push(ServedQuery {
            range: range.to_owned(),
            region: region.to_owned(),
            body: serde_json::from_slice(body).expect("query request must be JSON"),
            continuation: headers
                .get_optional_str(&HeaderName::from_static("x-ms-continuation"))
                .map(str::to_owned),
        });
    }
}

impl QueryWire {
    pub(super) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    pub(super) fn verify_backend_resume(
        &self,
        range: &str,
        continuation: &str,
        original_sql: &str,
        alternate: &Region,
        primary: &Region,
    ) -> TestResult {
        let queries = self.0.lock().unwrap();
        let first = |region: &Region| {
            queries
                .iter()
                .find(|q| q.range == range && q.region == region.as_str())
        };
        let mint =
            first(alternate).ok_or("no successful alternate query for checkpointed range")?;
        let resume = first(primary).ok_or("no successful primary query for checkpointed range")?;
        if mint.continuation.is_some()
            || !mint.body["query"]
                .as_str()
                .is_some_and(|sql| !sql.is_empty() && sql != original_sql)
            || mint.body.get("resumeFilter").is_some()
            || resume.body != mint.body
            || resume.continuation.as_deref() != Some(continuation)
        {
            return Err("primary did not reuse the alternate's rewritten query and exact backend continuation on the same range".into());
        }
        Ok(())
    }
}
