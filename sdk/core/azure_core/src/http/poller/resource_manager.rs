// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Poller helpers for Azure Resource Manager long-running operations (LRO).
//!
//! Azure Resource Manager polling is experimental and may change in future releases.

use crate::{
    error::{error_from_response, ErrorKind},
    http::{
        check_success,
        headers::{HeaderName, Headers, ACCEPT, RETRY_AFTER, RETRY_AFTER_MS, X_MS_RETRY_AFTER_MS},
        poller::{PollerContinuation, PollerResult, PollerState, PollerStatus, StatusMonitor},
        Context, Method, Pipeline, PipelineSendOptions, Poller, RawResponse, Request, Response,
        StatusCode, Url,
    },
    json,
    time::Duration,
};
use async_lock::Mutex;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use typespec_client_core::http::UrlExt;

pub(super) const AZURE_ASYNC_OPERATION: HeaderName =
    HeaderName::from_static("azure-asyncoperation");
const OPERATION_LOCATION: HeaderName = HeaderName::from_static("operation-location");
pub(super) const LOCATION: HeaderName = HeaderName::from_static("location");
const RETRY_HEADERS: &[HeaderName] = &[RETRY_AFTER_MS, X_MS_RETRY_AFTER_MS, RETRY_AFTER];

// Keep in sync with DEFAULT_RETRY_STATUS_CODES in
// sdk/core/typespec_client_core/src/http/policies/retry/mod.rs.
const DEFAULT_RETRY_STATUS_CODES: &[StatusCode] = &[
    StatusCode::RequestTimeout,
    StatusCode::TooManyRequests,
    StatusCode::InternalServerError,
    StatusCode::BadGateway,
    StatusCode::ServiceUnavailable,
    StatusCode::GatewayTimeout,
];

/// Options for [`new_poller()`].
#[derive(Debug, Clone)]
pub struct PollerOptions<'a> {
    /// Allows customization of the method call.
    pub context: Context<'a>,
    /// The time to wait between polling intervals in absence of a `retry-after` header.
    ///
    /// The default is 30 seconds. The minimum time enforced by [`new_poller()`] is 1 second.
    pub frequency: Duration,
}

impl Default for PollerOptions<'_> {
    fn default() -> Self {
        let options = crate::http::poller::PollerOptions::default();
        Self {
            context: options.context,
            frequency: options.frequency,
        }
    }
}

impl<'a> PollerOptions<'a> {
    /// Converts these options into an owned form so they can outlive the current scope.
    #[must_use]
    pub fn into_owned(self) -> PollerOptions<'static> {
        PollerOptions {
            context: self.context.into_owned(),
            frequency: self.frequency,
        }
    }
}

impl<'a> From<PollerOptions<'a>> for crate::http::poller::PollerOptions<'a> {
    fn from(options: PollerOptions<'a>) -> Self {
        Self {
            context: options.context,
            frequency: options.frequency,
        }
    }
}

/// Selects the final response for an Azure Resource Manager long-running operation.
///
/// Client implementations supply this value from the operation's definition. It applies only to
/// polling with the `azure-asyncoperation` or `operation-location` header. The original request
/// method and available result locations also determine whether a final GET is required.
///
/// Pass `None` to [`new_poller()`] when the operation does not specify a final-state selector.
/// The polling protocol, original request method, and response data determine the final result.
#[derive(Debug)]
pub enum FinalStateVia<M: StatusMonitor> {
    /// Uses the terminal `azure-asyncoperation` response for POST operations.
    ///
    /// PUT and PATCH operations fetch the original resource instead.
    AzureAsyncOperation,
    /// Uses the `location` response header to fetch the result when available.
    ///
    /// With `azure-asyncoperation`, this applies to POST operations; PUT and PATCH operations
    /// fetch the original resource instead.
    Location,
    /// Uses the original request URL for `azure-asyncoperation` POST, PUT, and PATCH operations.
    ///
    /// With `operation-location`, this selector does not override `resourceLocation` or the
    /// method-based defaults: PUT and PATCH fetch the original resource, and POST uses
    /// `location` when available.
    OriginalUrl,
    /// Extracts a result from the terminal `operation-location` response.
    ///
    /// The function receives the unmodified monitor response and returns the result response.
    /// It runs only when the result is inline: no `resourceLocation`, no original-resource GET
    /// for PUT or PATCH, and no `location` GET for POST. It does not run for other polling modes
    /// or unsuccessful operations. A 204 response has no result to extract. Errors are propagated
    /// when the poller is awaited.
    ///
    /// Preserve the response's status and headers when selecting its result body. Prefer a
    /// borrowing deserializer containing only the fields needed for extraction, rather than
    /// deserializing and serializing the complete result model.
    ///
    /// # Examples
    ///
    /// This example requires `serde` with the `derive` feature and `serde_json` with the
    /// `raw_value` feature. The borrowed JSON retains escaped strings and nested values.
    ///
    /// ```
    /// use azure_core::{
    ///     http::{
    ///         headers::Headers,
    ///         poller::{resource_manager::FinalStateVia, PollerStatus, StatusMonitor},
    ///         JsonFormat, RawResponse, Response, StatusCode,
    ///     },
    ///     Bytes,
    /// };
    /// use serde::Deserialize;
    /// use serde_json::value::RawValue;
    ///
    /// #[derive(Deserialize)]
    /// struct Monitor {
    ///     status: PollerStatus,
    /// }
    ///
    /// #[derive(Deserialize)]
    /// struct Resource {
    ///     id: String,
    /// }
    ///
    /// impl StatusMonitor for Monitor {
    ///     type Output = Resource;
    ///     type Format = JsonFormat;
    ///
    ///     fn status(&self) -> PollerStatus {
    ///         self.status.clone()
    ///     }
    /// }
    ///
    /// fn extract_result(response: Response<Monitor>) -> azure_core::Result<Response<Resource>> {
    ///     #[derive(Deserialize)]
    ///     struct Envelope<'a> {
    ///         #[serde(borrow)]
    ///         result: &'a RawValue,
    ///     }
    ///
    ///     let (status, headers, body) = response.deconstruct();
    ///     let bytes = Bytes::from(body);
    ///     let envelope: Envelope<'_> = serde_json::from_slice(&bytes)?;
    ///     let result = bytes.slice_ref(envelope.result.get().as_bytes());
    ///     Ok(RawResponse::from_bytes(status, headers, result).into())
    /// }
    ///
    /// let final_state_via = Some(FinalStateVia::OperationLocation(extract_result));
    /// let response = RawResponse::from_bytes(
    ///     StatusCode::Ok,
    ///     Headers::new(),
    ///     br#"{"status":"Succeeded","result":{"id":"resource-1"},"unused":true}"#.as_slice(),
    /// );
    /// if let Some(FinalStateVia::OperationLocation(extract)) = final_state_via {
    ///     let resource = extract(response.into())?.into_model()?;
    ///     assert_eq!(resource.id, "resource-1");
    /// }
    /// # Ok::<(), azure_core::Error>(())
    /// ```
    #[allow(clippy::type_complexity)]
    OperationLocation(fn(Response<M>) -> crate::Result<Response<M::Output, M::Format>>),
}

// Deriving Clone and Copy would unnecessarily require M to implement those traits.
impl<M: StatusMonitor> Clone for FinalStateVia<M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: StatusMonitor> Copy for FinalStateVia<M> {}

/// Creates a poller for an Azure Resource Manager long-running operation.
///
/// The request is sent when the poller is first polled or awaited. The initial response selects
/// the polling protocol in this order:
///
/// 1. `azure-asyncoperation`: GET the header's URL, reading top-level `status` from subsequent
///    responses. For POST, the initial response always starts polling; other methods use
///    `properties.provisioningState` from the initial response.
/// 2. `operation-location`: GET the header's URL, reading top-level `status` from both the
///    initial response and subsequent responses.
/// 3. `location`: GET the header's URL, following updated `location` headers. A supplied
///    `properties.provisioningState` determines completion; otherwise, subsequent HTTP 202
///    responses continue polling and other successful responses complete the operation.
/// 4. Without these headers, PUT and PATCH poll the original URL using
///    `properties.provisioningState`. An initial HTTP 200 without a state or HTTP 204 completes
///    immediately. HTTP 201 uses a supplied state, or continues polling if absent. HTTP 202
///    continues polling regardless of its state. Subsequent responses without a state succeed;
///    an empty subsequent body is an error unless the response is HTTP 204.
///
/// Other methods without polling headers complete with the initial response, except that
/// POST and DELETE returning HTTP 202 fail because no polling URL is available.
/// `Completed` also indicates success. An unknown nonempty state continues polling.
/// A terminal initial state skips monitor GETs, except for POST with `azure-asyncoperation`.
/// Polling URLs are validated only when another poll is required. Final-result URLs are
/// validated only when selected for retrieval.
/// Operation-monitor responses after the initial response require a nonempty `status`,
/// including when the HTTP status code is 204.
///
/// Awaiting the poller returns the final response typed as [`StatusMonitor::Output`].
/// Set `final_state_via` from the operation's definition; it affects result retrieval, not
/// polling protocol selection:
///
/// - With `azure-asyncoperation`, PUT and PATCH fetch the original URL. POST uses the original
///   URL for [`FinalStateVia::OriginalUrl`], the terminal monitor for
///   [`FinalStateVia::AzureAsyncOperation`], or the initial `location` header when available.
///   Other methods use the terminal response. A terminal HTTP 204 skips the final GET.
/// - With `operation-location`, [`FinalStateVia::Location`] uses the initial `location` header
///   when available. Otherwise, the terminal body's `resourceLocation` takes precedence,
///   followed by the original URL for PUT or PATCH and the initial `location` header for POST.
///   If no link applies, [`FinalStateVia::OperationLocation`] extracts the inline result;
///   without an extractor, the terminal body supplies the result.
/// - Body and location polling reuse the terminal response without an additional GET.
///
/// Pass `None` when no selector is specified to use these method- and response-based defaults.
/// Operations with no result use `()` as [`StatusMonitor::Output`]. The stream exposes
/// unmodified polling responses separately from the awaited final result.
///
/// Polling and final GET requests preserve the original `accept` header and use the original
/// `api-version` query parameter, replacing a service-supplied version when necessary.
/// Location polling continues after HTTP 408, 429, 500, 502, 503, or 504 even after pipeline
/// retries are exhausted. Polling honors retry-delay headers, otherwise using
/// [`PollerOptions::frequency`].
///
/// # Errors
///
/// Errors are returned when the poller is polled or awaited. They include request failures,
/// invalid polling URLs or response bodies, missing required polling headers or monitor
/// status, failed or canceled operations, and errors from an inline result extractor.
///
/// # Panics
///
/// Panics if [`PollerOptions::frequency`] is less than 1 second.
pub fn new_poller<'a, M>(
    pipeline: Pipeline,
    request: Request,
    final_state_via: Option<FinalStateVia<M>>,
    options: Option<PollerOptions<'a>>,
) -> Poller<M>
where
    M: StatusMonitor + DeserializeOwned + Send + 'static,
    M::Output: DeserializeOwned + Send + 'static,
    M::Format: Send + 'static,
{
    const API_VERSION_HEADER_NAME: &str = "api-version";
    let options = options.map(|options| options.into_owned().into());
    let polling = Arc::new(Mutex::new(None::<PollingInfo>));

    Poller::new(
        move |poller_state, poller_options| {
            let pipeline = pipeline.clone();
            let polling = polling.clone();
            let original_method = request.method();
            let resource_url = request.url().clone();
            let api_version = resource_url.query_pairs().find_map(|(k, v)| {
                if k.eq_ignore_ascii_case(API_VERSION_HEADER_NAME) {
                    return Some(v.into_owned());
                }
                None
            });
            let context = poller_options.context.clone();
            let accept = request.headers().get_optional_string(&ACCEPT);
            let mut request = request.clone();

            Box::pin(async move {
                if let PollerState::More(ref continuation) = poller_state {
                    let mut next_link = match continuation {
                        PollerContinuation::Links { next_link, .. } => next_link.clone(),
                    };

                    // Make sure the original api-version is always set.
                    if let Some(api_version) = api_version.as_deref() {
                        let mut qb = next_link.query_builder();
                        qb.set_pair(API_VERSION_HEADER_NAME, api_version);
                        qb.build();
                    }
                    request = Request::new(next_link, Method::Get);
                    if let Some(accept) = &accept {
                        request.insert_header(ACCEPT, accept.clone());
                    }
                }

                let location_poll = matches!(poller_state, PollerState::More(_))
                    && polling
                        .lock()
                        .await
                        .as_ref()
                        .is_some_and(|info| info.method == PollingMethod::Location);
                let response = loop {
                    let response = pipeline
                        .send(
                            &context,
                            &mut request,
                            Some(PipelineSendOptions {
                                skip_checks: location_poll,
                                ..Default::default()
                            }),
                        )
                        .await?;
                    // The pipeline already retries these codes. Exhausted retries must not
                    // terminate Location polling or replace its current polling URL.
                    let transient =
                        location_poll && DEFAULT_RETRY_STATUS_CODES.contains(&response.status());
                    if !transient {
                        break if location_poll {
                            check_success(response, None).await?
                        } else {
                            check_lro_response(response)?
                        };
                    }
                    let retry_after = crate::http::poller::get_retry_after(
                        response.headers(),
                        RETRY_HEADERS,
                        &poller_options,
                    );
                    crate::sleep::sleep(retry_after).await;
                };
                let (status_code, headers, body) = response.deconstruct();
                let retry_after =
                    crate::http::poller::get_retry_after(&headers, RETRY_HEADERS, &poller_options);
                let response: Response<M> =
                    RawResponse::from_bytes(status_code, headers.clone(), body).into();
                let polling = {
                    let mut info = polling.lock().await;
                    match info.as_ref() {
                        Some(info) => info.clone(),
                        None => {
                            let initial =
                                PollingInfo::new(&headers, request.url(), original_method);
                            *info = Some(initial.clone());
                            initial
                        }
                    }
                };
                let initial = matches!(poller_state, PollerState::Initial);
                let status = polling.status(&response, initial, original_method)?;
                let previous_next_link = match poller_state {
                    PollerState::Initial => None,
                    PollerState::More(PollerContinuation::Links { next_link, .. }) => {
                        Some(next_link)
                    }
                };

                if status == PollerStatus::Failed {
                    // An operation can fail with HTTP 200. Retain its response and
                    // deserialize service errors just like an HTTP failure.
                    return Err(error_from_response(response.to_raw_response()));
                }
                if status == PollerStatus::Canceled {
                    return Err(crate::Error::new(
                        ErrorKind::Other,
                        "Resource Manager long-running operation was canceled",
                    ));
                }

                Ok(match status {
                    PollerStatus::InProgress => {
                        let next_link = polling.next_link(
                            &headers,
                            request.url(),
                            &resource_url,
                            previous_next_link.as_ref(),
                        )?;
                        PollerResult::InProgress {
                            response,
                            retry_after,
                            continuation: PollerContinuation::Links {
                                next_link,
                                final_link: None,
                            },
                        }
                    }
                    PollerStatus::Succeeded => {
                        let final_link = polling.final_link(
                            final_state_via,
                            original_method,
                            &resource_url,
                            &response,
                            request.url(),
                        )?;
                        let terminal_response = response.to_raw_response();
                        PollerResult::Succeeded {
                            response,
                            target: Box::new(move || {
                                let pipeline = pipeline.clone();
                                let context = context.clone();
                                Box::pin(async move {
                                    let Some(mut final_link) = final_link else {
                                        if polling.method == PollingMethod::OperationLocation
                                            && terminal_response.status() != StatusCode::NoContent
                                        {
                                            if let Some(FinalStateVia::OperationLocation(extract)) =
                                                final_state_via
                                            {
                                                return extract(terminal_response.into());
                                            }
                                        }
                                        return Ok(terminal_response.into());
                                    };

                                    // Make sure the original api-version is always set.
                                    if let Some(api_version) = api_version.as_deref() {
                                        let mut qb = final_link.query_builder();
                                        qb.set_pair(API_VERSION_HEADER_NAME, api_version);
                                        qb.build();
                                    }

                                    let mut request = Request::new(final_link, Method::Get);
                                    if let Some(accept) = accept {
                                        request.insert_header(ACCEPT, accept);
                                    }
                                    let response = check_lro_response(
                                        pipeline.send(&context, &mut request, None).await?,
                                    )?;
                                    let (status, headers, body) = response.deconstruct();
                                    Ok(RawResponse::from_bytes(status, headers, body).into())
                                })
                            }),
                        }
                    }
                    _ => PollerResult::Done { response },
                })
            })
        },
        options,
    )
}

#[derive(Clone, Copy, PartialEq)]
enum PollingMethod {
    AzureAsyncOperation,
    OperationLocation,
    Location,
    Body,
    Nop,
}

#[derive(Clone)]
struct PollingInfo {
    method: PollingMethod,
    location: Option<String>,
    operation_url: Option<String>,
    request_url: Url,
}

impl PollingInfo {
    fn new(headers: &Headers, request_url: &Url, method: Method) -> Self {
        let async_url = get_header_value(headers, &AZURE_ASYNC_OPERATION);
        let operation_url = if async_url.is_none() {
            get_header_value(headers, &OPERATION_LOCATION)
        } else {
            None
        };
        let location = get_header_value(headers, &LOCATION);
        let method = if async_url.is_some() {
            PollingMethod::AzureAsyncOperation
        } else if operation_url.is_some() {
            PollingMethod::OperationLocation
        } else if location.is_some() {
            PollingMethod::Location
        } else if matches!(method, Method::Put | Method::Patch) {
            PollingMethod::Body
        } else {
            PollingMethod::Nop
        };
        Self {
            method,
            location: location.map(str::to_owned),
            operation_url: async_url.or(operation_url).map(str::to_owned),
            request_url: request_url.clone(),
        }
    }

    fn status<M>(
        &self,
        response: &Response<M>,
        initial: bool,
        original_method: Method,
    ) -> crate::Result<PollerStatus> {
        if self.method == PollingMethod::Nop {
            return if response.status() == StatusCode::Accepted
                && matches!(original_method, Method::Post | Method::Delete)
            {
                Err(crate::Error::new(
                    ErrorKind::DataConversion,
                    "Resource Manager long-running operation response is missing a polling URL",
                ))
            } else {
                Ok(PollerStatus::Succeeded)
            };
        }
        if self.method == PollingMethod::Body && response.status() == StatusCode::NoContent {
            return Ok(PollerStatus::Succeeded);
        }
        if initial
            && self.method == PollingMethod::AzureAsyncOperation
            && original_method == Method::Post
        {
            // A resource's provisioning state does not describe the POST action's progress.
            return Ok(PollerStatus::InProgress);
        }

        #[derive(serde::Deserialize)]
        struct Monitor {
            properties: Option<Properties>,
        }
        #[derive(serde::Deserialize)]
        struct Properties {
            #[serde(rename = "provisioningState")]
            provisioning_state: Option<String>,
        }

        // Resource status is only properties.provisioningState. In particular,
        // a resource's unrelated top-level status can have any JSON shape.
        // Operation endpoints instead require top-level status:
        // https://learn.microsoft.com/en-us/azure/azure-resource-manager/management/async-operations#azure-asyncoperation-request-and-response
        let operation_monitor = self.method == PollingMethod::OperationLocation
            || (!initial && self.method == PollingMethod::AzureAsyncOperation);
        let status = if response.body().is_empty() {
            None
        } else if operation_monitor {
            #[derive(serde::Deserialize)]
            struct OperationMonitor {
                status: Option<String>,
            }
            let monitor: OperationMonitor = json::from_json(response.body())?;
            monitor.status
        } else {
            let monitor: Monitor = json::from_json(response.body())?;
            monitor.properties.and_then(|p| p.provisioning_state)
        };
        let status = status.filter(|status| !status.is_empty());
        if initial && self.method == PollingMethod::Body {
            match response.status() {
                StatusCode::Accepted => return Ok(PollerStatus::InProgress),
                StatusCode::Created if status.is_none() => return Ok(PollerStatus::InProgress),
                _ => {}
            }
        }
        if let Some(status) = status {
            return Ok(match PollerStatus::from(status.as_str()) {
                PollerStatus::UnknownValue(value) if value.eq_ignore_ascii_case("completed") => {
                    PollerStatus::Succeeded
                }
                PollerStatus::UnknownValue(_) => PollerStatus::InProgress,
                status => status,
            });
        }
        if matches!(
            self.method,
            PollingMethod::AzureAsyncOperation | PollingMethod::OperationLocation
        ) {
            return if initial {
                Ok(PollerStatus::InProgress)
            } else {
                Err(crate::Error::new(
                    ErrorKind::DataConversion,
                    "Resource Manager polling response is missing an operation status",
                ))
            };
        }
        if initial && self.method == PollingMethod::Location {
            return Ok(PollerStatus::InProgress);
        }
        if self.method == PollingMethod::Body && !initial && response.body().is_empty() {
            return Err(crate::Error::new(
                ErrorKind::DataConversion,
                "Resource Manager polling response has an empty body",
            ));
        }
        // Missing provisioningState means success for a resource. Location
        // responses additionally use HTTP 202 to indicate that polling must continue.
        Ok(
            if self.method == PollingMethod::Location && response.status() == StatusCode::Accepted {
                PollerStatus::InProgress
            } else {
                PollerStatus::Succeeded
            },
        )
    }

    fn next_link(
        &self,
        headers: &Headers,
        request_url: &Url,
        resource_url: &Url,
        previous_next_link: Option<&Url>,
    ) -> crate::Result<Url> {
        if let Some(url) = &self.operation_url {
            if let Some(url) = previous_next_link {
                return Ok(url.clone());
            }
            let header = if self.method == PollingMethod::AzureAsyncOperation {
                &AZURE_ASYNC_OPERATION
            } else {
                &OPERATION_LOCATION
            };
            return resolve_header_url(url, header, &self.request_url);
        }
        if self.method == PollingMethod::Location {
            if let Some(url) = get_location(headers, request_url)? {
                return Ok(url);
            }
            if let Some(url) = previous_next_link {
                return Ok(url.clone());
            }
            return self
                .location_url()
                .map(|url| url.unwrap_or_else(|| resource_url.clone()));
        }
        Ok(resource_url.clone())
    }

    fn location_url(&self) -> crate::Result<Option<Url>> {
        self.location
            .as_deref()
            .map(|value| resolve_header_url(value, &LOCATION, &self.request_url))
            .transpose()
    }

    fn final_link<M: StatusMonitor>(
        &self,
        final_state_via: Option<FinalStateVia<M>>,
        original_method: Method,
        resource_url: &Url,
        response: &Response<M>,
        response_url: &Url,
    ) -> crate::Result<Option<Url>> {
        if !matches!(
            self.method,
            PollingMethod::AzureAsyncOperation | PollingMethod::OperationLocation
        ) {
            return Ok(None);
        }

        if self.method == PollingMethod::AzureAsyncOperation {
            if response.status() == StatusCode::NoContent {
                return Ok(None);
            }
            return Ok(match original_method {
                Method::Put | Method::Patch => Some(resource_url.clone()),
                Method::Post => match final_state_via {
                    Some(FinalStateVia::AzureAsyncOperation) => None,
                    Some(FinalStateVia::OriginalUrl) => Some(resource_url.clone()),
                    _ => self.location_url()?,
                },
                _ => None,
            });
        }

        if matches!(final_state_via, Some(FinalStateVia::Location)) && self.location.is_some() {
            return self.location_url();
        }
        if !response.body().is_empty() {
            #[derive(serde::Deserialize)]
            struct ResourceLocation {
                #[serde(default, rename = "resourceLocation")]
                resource_location: String,
            }
            let result: ResourceLocation = json::from_json(response.body())?;
            if !result.resource_location.is_empty() {
                return response_url
                    .join(&result.resource_location)
                    .map(Some)
                    .map_err(|error| {
                        crate::Error::with_error(
                            ErrorKind::DataConversion,
                            error,
                            "invalid Resource Manager long-running operation resourceLocation",
                        )
                    });
            }
        }
        Ok(match original_method {
            Method::Put | Method::Patch => Some(resource_url.clone()),
            Method::Post => self.location_url()?,
            _ => None,
        })
    }
}

fn check_lro_response(response: RawResponse) -> crate::Result<RawResponse> {
    if matches!(
        response.status(),
        StatusCode::Ok | StatusCode::Created | StatusCode::Accepted | StatusCode::NoContent
    ) {
        Ok(response)
    } else {
        Err(error_from_response(response))
    }
}

fn get_location(headers: &Headers, request_url: &Url) -> crate::Result<Option<Url>> {
    get_header_url(headers, &LOCATION, request_url)
}

fn get_header_url(
    headers: &Headers,
    header_name: &HeaderName,
    request_url: &Url,
) -> crate::Result<Option<Url>> {
    get_header_value(headers, header_name)
        .map(|value| resolve_header_url(value, header_name, request_url))
        .transpose()
}

fn get_header_value<'a>(headers: &'a Headers, header_name: &HeaderName) -> Option<&'a str> {
    headers
        .get_optional_str(header_name)
        .filter(|value| !value.is_empty())
}

fn resolve_header_url(
    value: &str,
    header_name: &HeaderName,
    request_url: &Url,
) -> crate::Result<Url> {
    if let Ok(url) = Url::parse(value) {
        return Ok(url);
    }

    request_url.join(value).map_err(|error| {
        crate::Error::with_error(
            ErrorKind::DataConversion,
            error,
            format!(
                "invalid Resource Manager long-running operation URL in '{}': {value}",
                header_name.as_str(),
            ),
        )
    })
}

#[cfg(test)]
mod tests;
