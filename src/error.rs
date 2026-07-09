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
    http::StatusCode,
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
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let status = match &self {
            GatewayError::Config(_) => StatusCode::INTERNAL_SERVER_ERROR,
            GatewayError::NoPresentationContext(_) => StatusCode::SERVICE_UNAVAILABLE,
            GatewayError::DicomParse(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, self.to_string()).into_response()
    }
}
