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
//! Adapters from this editor's field structs to the library's probe targets.
//!
//! The probes themselves live in `dicom_gateway::probe`, so the browser editor
//! runs exactly the same checks against exactly the same code.

use dicom_gateway::probe::{DicomWebTarget, DimseTarget};

use super::models::{DicomWebBackendEdit, DimseClientEdit};

/// The DIMSE backend fields, as a probe target.
pub(super) fn dimse_target(dc: &DimseClientEdit) -> DimseTarget {
    {
        DimseTarget {
            host: dc.host.clone(),
            port: dc.port.clone(),
            calling_aet: dc.calling_aet.clone(),
            called_aet: dc.called_aet.clone(),
            auth_token: dc.auth_token.clone(),
            use_tls: dc.use_tls,
            tls_server_name: dc.tls_server_name.clone(),
            tls_ca_cert: dc.tls_ca_cert.clone(),
            tls_client_cert: dc.tls_client_cert.clone(),
            tls_client_key: dc.tls_client_key.clone(),
        }
    }
}

/// The DICOMWeb backend fields, as a probe target.
pub(super) fn dicomweb_target(dw: &DicomWebBackendEdit) -> DicomWebTarget {
    {
        DicomWebTarget {
            endpoint: dw.endpoint.clone(),
            path: dw.path.clone(),
            auth_token: dw.auth_token.clone(),
            use_tls: dw.use_tls,
            tls_server_name: dw.tls_server_name.clone(),
            tls_ca_cert: dw.tls_ca_cert.clone(),
            tls_client_cert: dw.tls_client_cert.clone(),
            tls_client_key: dw.tls_client_key.clone(),
        }
    }
}
