// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md

//! Shared helpers for constructing CFP-specific [`CosmosError`] values.

use azure_core::http::StatusCode;

use crate::{CosmosError, CosmosStatus};

/// Builds a CFP [`CosmosError`] with an explicit HTTP status code and message.
pub(crate) fn with_status(status: StatusCode, message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(status))
        .with_message(message.into())
        .build()
}

/// Builds a `400 BadRequest` error for invalid CFP configuration or coordination records.
pub(crate) fn bad_request(message: impl Into<String>) -> CosmosError {
    with_status(StatusCode::BadRequest, message)
}

/// Builds a `400 BadRequest` error preserving an underlying parsing or serialization cause.
pub(crate) fn bad_request_with_source(
    message: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.into())
        .with_source(source)
        .build()
}

/// Builds a `409 Conflict` error for lease-coordination, ownership, or split-recovery conflicts.
pub(crate) fn conflict(message: impl Into<String>) -> CosmosError {
    with_status(StatusCode::Conflict, message)
}

/// Builds a `500 InternalServerError` for unexpected internal CFP state failures.
pub(crate) fn internal(message: impl Into<String>) -> CosmosError {
    with_status(StatusCode::InternalServerError, message)
}

/// Builds a `410/1002` error signaling that CFP planning requires explicit split recovery.
pub(crate) fn split_recovery_required() -> CosmosError {
    CosmosError::builder()
        .with_status(crate::error::status_codes::PARTITION_KEY_RANGE_GONE)
        .with_message("CFP planning requires explicit lease split recovery")
        .build()
}
