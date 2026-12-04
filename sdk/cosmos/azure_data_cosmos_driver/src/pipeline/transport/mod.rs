// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Executes requests and transport-level retries against a fixed endpoint.
//!
//! The operation pipeline owns routing, failover, and session recovery.
//!
//! Inline small pipeline-stage helpers; retain larger I/O and recovery functions for backtraces.

use crate::{
    clock::Clock,
    diagnostics::{DiagnosticsContextBuilder, PipelineKind, RequestSentStatus, TransportSecurity},
    driver::pipeline::operation_pipeline::SessionTokenRetryState,
    models::Credential,
    pipeline::{
        transport::{
            adaptive_transport::AdaptiveTransport,
            recovery::{ThrottleRetryPolicy, TransportRetryProgress},
            types::{TransportRequest, TransportResult},
        },
        RecoveryAction,
    },
};
use azure_core::http::headers::HeaderValue;

pub(crate) mod adaptive_transport;
mod authorization;
pub(crate) mod connectivity_probe;
pub(crate) mod cosmos_headers;
mod cosmos_transport;
pub(crate) mod cosmos_transport_client;
mod deadline;
mod diagnostics;
mod dispatch;
#[cfg(feature = "fault_injection")]
mod fault_injection;
mod gateway_v2;
pub(crate) mod http_client_factory;
#[cfg(feature = "__internal_transport_observer")]
pub mod observer;
pub(crate) mod recovery;
mod request;
pub(crate) mod request_signing;
#[cfg(feature = "reqwest")]
pub(crate) mod reqwest_transport_client;
mod sent_status;
mod sharded_transport;
pub(crate) mod types;

pub(crate) use authorization::AuthorizationContext;
pub(crate) use cosmos_transport::{uses_dataplane_pipeline, CosmosTransport};
pub(crate) use gateway_v2::eligibility::is_operation_supported_by_gateway_v2;
#[cfg(feature = "fault_injection")]
pub(crate) use gateway_v2::unwrap_response_for_gateway_v2;
#[cfg(test)]
pub(crate) use gateway_v2::{wrap_request_for_gateway_v2, GatewayV2Headers};
pub(crate) use sharded_transport::EndpointKey;

/// Fixed routing, identity, and retry limits for one transport invocation.
pub(crate) struct TransportPipelineConfig<'a> {
    pub allow_sent_transport_retry: bool,
    pub user_agent: &'a HeaderValue,
    pub client_id: &'a HeaderValue,
    pub pipeline_type: PipelineKind,
    pub transport_security: TransportSecurity,
    pub endpoint_key: EndpointKey,
    pub account_name: Option<String>,
    pub collection_rid: Option<String>,
    pub throttle_policy: ThrottleRetryPolicy,
}

/// I/O dependencies shared by the preparation, dispatch, and recovery stages.
pub(crate) struct TransportPipelineServices<'a> {
    pub transport: &'a AdaptiveTransport,
    pub credential: &'a Credential,
    pub clock: Clock,
}

/// Prepares and dispatches a request, recovering failures only against the same target.
pub(crate) async fn execute(
    mut request: TransportRequest,
    config: &TransportPipelineConfig<'_>,
    services: &TransportPipelineServices<'_>,
    diagnostics: &mut DiagnosticsContextBuilder,
    mut session: Option<SessionTokenRetryState<'_>>,
) -> TransportResult {
    let mut progress = TransportRetryProgress::default();
    // Socket resends reuse the policy dispatch's headers without advancing its history.
    #[cfg(feature = "unstable_dtx")]
    let mut record_dtx_dispatch = true;
    loop {
        if request.deadline.exceeded(services.clock.now()) {
            tracing::trace!("transport pipeline: deadline exceeded before attempt");
            return TransportResult::deadline_exceeded(RequestSentStatus::NotSent);
        }

        #[cfg(feature = "unstable_dtx")]
        if record_dtx_dispatch {
            if let Some(tracker) = &request.dtx_dispatch_tracker {
                let (is_retry, is_cross_region) =
                    tracker.record_dispatch(request.endpoint.region().map(|r| r.as_str()));
                for (name, value) in [
                    (crate::models::DTX_IS_RETRY_HEADER, is_retry),
                    (
                        crate::models::DTX_IS_CROSS_REGION_REDIRECT_HEADER,
                        is_cross_region,
                    ),
                ] {
                    request.headers.insert(
                        azure_core::http::headers::HeaderName::from_static(name),
                        azure_core::http::headers::HeaderValue::from_static(if value {
                            "True"
                        } else {
                            "False"
                        }),
                    );
                }
            }
        }

        if let Some(state) = &mut session {
            state.scope_gateway_request(&mut request);
        }
        let mut request_diagnostics =
            diagnostics::start_attempt(&request, config, services, &progress, diagnostics);
        let prepared = match request::prepare(
            &request,
            config,
            services.credential,
            services.clock.clone(),
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                diagnostics::fail_preparation(&error, &mut request_diagnostics);
                return error.into();
            }
        };
        diagnostics::start_transport(&mut request_diagnostics);

        #[cfg(feature = "__internal_transport_observer")]
        let prepared = observer::attach_context(
            prepared,
            &request,
            progress.execution_context(request.execution_context),
        );

        #[cfg(feature = "fault_injection")]
        let (prepared, collector) = fault_injection::attach_collector(
            prepared,
            request_diagnostics.fault_injection_enabled(),
        );

        let outcome = dispatch::send(
            &prepared,
            services.transport,
            progress.excluded_shard_id.take(),
            &config.endpoint_key,
            &mut request_diagnostics,
            services.clock.clone(),
        )
        .await;
        diagnostics::complete_attempt(&outcome, &mut request_diagnostics);

        #[cfg(feature = "fault_injection")]
        fault_injection::record_evaluations(collector, &mut request_diagnostics);
        let result = match &outcome {
            Ok(result) => result,
            Err(error) => error.result(),
        };
        tracing::debug!(outcome = ?result.outcome, "transport request complete");
        if let (Some(state), Some(id)) = (
            &session,
            result
                .cosmos_headers()
                .and_then(|headers| headers.partition_key_range_id.as_ref()),
        ) {
            state.response_range.get_or_init(|| id.clone().into());
        }

        #[cfg(feature = "unstable_dtx")]
        let throttle_before_recovery = progress.throttle;
        match outcome {
            Ok(result) => return result,
            Err(error) => match recovery::recover(
                error,
                &request,
                config,
                services.transport,
                &mut progress,
                services.clock.clone(),
            )
            .await
            {
                RecoveryAction::Retry => {
                    #[cfg(feature = "unstable_dtx")]
                    {
                        record_dtx_dispatch = progress.throttle != throttle_before_recovery;
                    }
                    continue;
                }
                RecoveryAction::Fail(result) => return result,
            },
        }
    }
}

#[cfg(test)]
mod tests;
