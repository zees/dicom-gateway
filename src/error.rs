/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, GatewayError>;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("Configuration error: {0}")]
    Config(String),

    /// A DIMSE connection or protocol error (stringified to avoid tight
    /// coupling to the specific dicom-ul error type).
    #[error("DIMSE error: {0}")]
    Dimse(String),

    /// The DIMSE server returned a non-success, non-pending status code.
    #[error("DIMSE status 0x{0:04X}")]
    DimseStatus(u16),

    /// No accepted presentation context was found for the required SOP class.
    #[error("No accepted presentation context for abstract syntax '{0}'")]
    NoPresentationContext(&'static str),

    /// The PACS sent an unexpected PDU type mid-operation.
    #[error("Unexpected PDU received during DIMSE operation")]
    UnexpectedPdu,

    /// A DICOM dataset could not be parsed or encoded.
    #[error("DICOM parse/encode error: {0}")]
    DicomParse(String),

    #[error("JSON serialisation error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// The backend is at capacity for now: the outbound connection pool stayed
    /// full, the PACS kept refusing associations, or the DICOMweb server kept
    /// shedding requests. Worth trying again shortly.
    #[error("Backend busy: {0}")]
    BackendBusy(String),

    /// The backend did not answer in time.
    #[error("Backend timed out: {0}")]
    BackendTimeout(String),

    /// The server the gateway relays to failed or could not be reached.
    #[error("Backend error: {0}")]
    Backend(String),

    /// The gateway's own backend, the local archive, failed.
    #[error("Internal error: {0}")]
    Internal(String),

    /// The backend service an operation needs is switched off in the
    /// configuration's `disabled_services`.
    #[error("Service disabled: {0}")]
    ServiceDisabled(String),

    /// What was asked for does not exist: an instance, a bulk data element,
    /// a frame.
    #[error("Not found: {0}")]
    NotFound(String),

    /// The data exists but not in a form the request's `Accept` admits.
    #[error("Not acceptable: {0}")]
    NotAcceptable(String),

    /// The query asks for something the archive cannot answer correctly: a
    /// key it cannot match on, or one that needs a narrower scope. Refused
    /// rather than answered without the key (plan 37).
    #[error("{0}")]
    BadQuery(String),

    /// The PACS completed a retrieve but failed this many of its
    /// sub-operations: instances the requester will not receive.
    #[error("the PACS failed {0} sub-operation(s) of the retrieve")]
    SubOperationsFailed(u16),
}

impl GatewayError {
    /// A DIMSE error with its whole source chain: dicom-ul's top-level
    /// messages ("failed to receive pdu") leave the actual cause to the source.
    pub fn dimse(error: impl std::error::Error) -> Self {
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        GatewayError::Dimse(message)
    }

    /// Classify a failure a backend reported, for a frontend to answer with.
    ///
    /// Busy and timeout are tagged where they happen and survive any context
    /// added on the way up. Anything else is the failure of the server the
    /// gateway relays to (`relay`, answered 502 Bad Gateway), or the gateway's
    /// own when the backend is the local archive (500).
    pub fn from_backend(error: anyhow::Error, relay: bool) -> Self {
        for cause in error.chain() {
            match cause.downcast_ref::<GatewayError>() {
                Some(GatewayError::BackendBusy(m)) => return GatewayError::BackendBusy(m.clone()),
                Some(GatewayError::BackendTimeout(m)) => return GatewayError::BackendTimeout(m.clone()),
                Some(GatewayError::ServiceDisabled(m)) => return GatewayError::ServiceDisabled(m.clone()),
                Some(GatewayError::NotFound(m)) => return GatewayError::NotFound(m.clone()),
                Some(GatewayError::NotAcceptable(m)) => return GatewayError::NotAcceptable(m.clone()),
                Some(GatewayError::BadQuery(m)) => return GatewayError::BadQuery(m.clone()),
                _ => {}
            }
        }
        let message = format!("{error:#}");
        if relay { GatewayError::Backend(message) } else { GatewayError::Internal(message) }
    }

    /// The message of a refused query anywhere in `error`'s chain: the Error
    /// Comment of a C-FIND failure.
    pub fn bad_query(error: &anyhow::Error) -> Option<&str> {
        error.chain().find_map(|cause| match cause.downcast_ref::<GatewayError>() {
            Some(GatewayError::BadQuery(m)) => Some(m.as_str()),
            _ => None,
        })
    }

    /// How many instances an error on a retrieve stream stands for: the
    /// PACS's count of failed sub-operations, otherwise one.
    pub fn failed_instances(error: &anyhow::Error) -> u16 {
        error
            .chain()
            .find_map(|cause| match cause.downcast_ref::<GatewayError>() {
                Some(GatewayError::SubOperationsFailed(n)) => Some(*n),
                _ => None,
            })
            .unwrap_or(1)
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let status = match &self {
            GatewayError::NoPresentationContext(_) | GatewayError::BackendBusy(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            GatewayError::BackendTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            // The gateway, as configured, cannot do this at all.
            GatewayError::ServiceDisabled(_) => StatusCode::NOT_IMPLEMENTED,
            GatewayError::Backend(_) => StatusCode::BAD_GATEWAY,
            GatewayError::DicomParse(_) | GatewayError::BadQuery(_) => StatusCode::BAD_REQUEST,
            GatewayError::NotFound(_) => StatusCode::NOT_FOUND,
            GatewayError::NotAcceptable(_) => StatusCode::NOT_ACCEPTABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if matches!(self, GatewayError::BackendBusy(_)) {
            // The same hint the frontend's own load shedding gives.
            return (status, [(header::RETRY_AFTER, "1")], self.to_string()).into_response();
        }
        (status, self.to_string()).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_failures_map_to_gateway_statuses() {
        for (error, status) in [
            (GatewayError::BackendBusy("x".into()), StatusCode::SERVICE_UNAVAILABLE),
            (GatewayError::BackendTimeout("x".into()), StatusCode::GATEWAY_TIMEOUT),
            (GatewayError::Backend("x".into()), StatusCode::BAD_GATEWAY),
            (GatewayError::Internal("x".into()), StatusCode::INTERNAL_SERVER_ERROR),
            (GatewayError::ServiceDisabled("x".into()), StatusCode::NOT_IMPLEMENTED),
            (GatewayError::BadQuery("x".into()), StatusCode::BAD_REQUEST),
        ] {
            assert_eq!(error.into_response().status(), status);
        }
    }

    #[test]
    fn only_busy_answers_carry_retry_after() {
        let busy = GatewayError::BackendBusy("pool full".into()).into_response();
        assert_eq!(busy.headers().get(header::RETRY_AFTER).unwrap(), "1");
        let failed = GatewayError::Backend("refused".into()).into_response();
        assert!(failed.headers().get(header::RETRY_AFTER).is_none());
    }

    #[test]
    fn busy_and_timeout_survive_added_context() {
        let busy = anyhow::Error::new(GatewayError::BackendBusy("all 10 in use".into()))
            .context("C-GET backend retrieve error");
        assert!(matches!(
            GatewayError::from_backend(busy, true),
            GatewayError::BackendBusy(m) if m == "all 10 in use"
        ));
        let timeout = anyhow::Error::new(GatewayError::BackendTimeout("no answer".into()));
        assert!(matches!(GatewayError::from_backend(timeout, false), GatewayError::BackendTimeout(_)));
        let disabled = anyhow::Error::new(GatewayError::ServiceDisabled("C-FIND".into()))
            .context("C-FIND backend error");
        assert!(matches!(GatewayError::from_backend(disabled, true), GatewayError::ServiceDisabled(_)));
    }

    #[test]
    fn a_refused_query_survives_added_context() {
        let refused = anyhow::Error::new(GatewayError::BadQuery("(300C,0060) needs SeriesInstanceUID".into()))
            .context("archive find");
        assert!(matches!(
            GatewayError::from_backend(refused, false),
            GatewayError::BadQuery(m) if m.starts_with("(300C,0060)")
        ));
    }

    /// The message of a refused query, if `error` is one.
    #[test]
    fn bad_query_message_is_found_in_the_chain() {
        let refused = anyhow::Error::new(GatewayError::BadQuery("no".into())).context("C-FIND backend error");
        assert_eq!(GatewayError::bad_query(&refused), Some("no"));
        assert_eq!(GatewayError::bad_query(&anyhow::anyhow!("other")), None);
    }

    #[test]
    fn a_retrieve_error_stands_for_its_failed_sub_operations_or_one_instance() {
        let lost = anyhow::Error::new(GatewayError::SubOperationsFailed(5)).context("C-GET");
        assert_eq!(GatewayError::failed_instances(&lost), 5);
        assert_eq!(GatewayError::failed_instances(&anyhow::anyhow!("stream broke")), 1);
    }

    #[test]
    fn other_failures_blame_the_relayed_server_or_the_archive() {
        let refused = || anyhow::Error::new(GatewayError::Dimse("could not connect to server".into()));
        assert!(matches!(
            GatewayError::from_backend(refused(), true),
            GatewayError::Backend(m) if m.contains("could not connect")
        ));
        assert!(matches!(GatewayError::from_backend(refused(), false), GatewayError::Internal(_)));
    }
}
